use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tempfile::tempdir;

use super::*;

fn system_git() -> PathBuf {
    for candidate in [
        "/usr/bin/git",
        "/opt/homebrew/bin/git",
        "/usr/local/bin/git",
    ] {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return p;
        }
    }
    let out = Command::new("which").arg("git").output().unwrap();
    PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new(system_git())
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn setup_conflicting_repos() -> (tempfile::TempDir, PathBuf) {
    let root = tempdir().unwrap();
    let bare = root.path().join("origin.git");
    let work = root.path().join("work");
    let other = root.path().join("other");
    std::fs::create_dir_all(&bare).unwrap();
    run_git(&bare, &["init", "--bare", "-b", "main"]);

    run_git(
        root.path(),
        &["clone", bare.to_str().unwrap(), work.to_str().unwrap()],
    );
    std::fs::write(work.join("shared.rs"), "fn value() -> i32 { 1 }\n").unwrap();
    run_git(&work, &["add", "shared.rs"]);
    run_git(&work, &["commit", "-m", "initial"]);
    run_git(&work, &["push", "-u", "origin", "main"]);

    // Feature branch modifies shared.rs.
    run_git(&work, &["checkout", "-b", "feat/work"]);
    std::fs::write(work.join("shared.rs"), "fn value() -> i32 { 2 }\n").unwrap();
    run_git(&work, &["commit", "-am", "feature change"]);

    // Another clone advances origin/main on the exact same line.
    run_git(
        root.path(),
        &["clone", bare.to_str().unwrap(), other.to_str().unwrap()],
    );
    std::fs::write(other.join("shared.rs"), "fn value() -> i32 { 3 }\n").unwrap();
    run_git(&other, &["commit", "-am", "main advance"]);
    run_git(&other, &["push", "origin", "main"]);

    (root, work)
}

fn base_req(repo: &Path) -> StaleBaseCheckRequest {
    StaleBaseCheckRequest {
        git: system_git(),
        repository: repo.to_path_buf(),
        remote: "origin".into(),
        default_branch: "main".into(),
        target_branch: "main".into(),
        enabled: true,
        human_driven: false,
        host_has_stop_hook: true,
        peer_only_conflict: false,
        prior_refusals_for_head: 0,
        timeout: Duration::from_secs(5),
    }
}

#[test]
fn conflicting_branch_is_refused_then_accepted_after_merging_main() {
    let (_root, work) = setup_conflicting_repos();
    let req = base_req(&work);

    // Enabled by default unless opted out via .agentscm/no-stale-base-gate.
    assert!(stale_base_gate_enabled(&work));
    std::fs::create_dir_all(work.join(".agentscm")).unwrap();
    std::fs::write(work.join(".agentscm/no-stale-base-gate"), b"disabled\n").unwrap();
    assert!(!stale_base_gate_enabled(&work));
    std::fs::remove_file(work.join(".agentscm/no-stale-base-gate")).unwrap();
    assert_eq!(
        stale_base_stop_check(&StaleBaseCheckRequest {
            enabled: false,
            ..req.clone()
        }),
        StaleBaseVerdict::Allow { reason: "disabled" }
    );

    // Conflicting branch is refused with one imperative line naming file and merge command.
    let verdict = stale_base_stop_check(&req);
    let StaleBaseVerdict::Refuse {
        head_sha,
        conflicted_paths,
        imperative_line,
        ..
    } = verdict
    else {
        panic!("expected Refuse, got {verdict:?}");
    };
    assert_eq!(conflicted_paths, vec!["shared.rs"]);
    assert!(!imperative_line.contains('\n'));
    assert!(imperative_line.contains("shared.rs"));
    assert!(imperative_line.contains("git fetch origin main && git merge origin/main"));

    // Two-refusal cap lets the 3rd attempt on the same HEAD finish.
    let mut tracker = StaleBaseRefusalTracker::default();
    assert_eq!(tracker.record_refusal(&head_sha), 1);
    assert_eq!(tracker.record_refusal(&head_sha), 2);
    assert_eq!(
        stale_base_stop_check(&StaleBaseCheckRequest {
            prior_refusals_for_head: tracker.count(&head_sha),
            ..req.clone()
        }),
        StaleBaseVerdict::Allow {
            reason: "refusal_cap_reached"
        }
    );

    // Resolve the merge with origin/main -> accepted as Clean.
    // Expected to stop on the conflict; the identity lets it get there where no global one is set.
    let _ = Command::new(system_git())
        .current_dir(&work)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(["merge", "origin/main"])
        .output()
        .unwrap();
    // While unmerged paths exist, the gate must not refuse.
    assert_eq!(
        stale_base_stop_check(&req),
        StaleBaseVerdict::Allow {
            reason: "resolving_conflict"
        }
    );

    std::fs::write(work.join("shared.rs"), "fn value() -> i32 { 2 + 3 }\n").unwrap();
    run_git(&work, &["add", "shared.rs"]);
    run_git(&work, &["commit", "-m", "merge origin/main"]);
    assert_eq!(stale_base_stop_check(&req), StaleBaseVerdict::Clean);
}

#[test]
fn non_refusal_guards_and_fetch_failure_let_agent_finish() {
    let (_root, work) = setup_conflicting_repos();
    let req = base_req(&work);

    assert_eq!(
        stale_base_stop_check(&StaleBaseCheckRequest {
            peer_only_conflict: true,
            ..req.clone()
        }),
        StaleBaseVerdict::Allow {
            reason: "peer_only_conflict"
        }
    );
    assert_eq!(
        stale_base_stop_check(&StaleBaseCheckRequest {
            human_driven: true,
            ..req.clone()
        }),
        StaleBaseVerdict::Allow {
            reason: "human_driven"
        }
    );
    assert_eq!(
        stale_base_stop_check(&StaleBaseCheckRequest {
            target_branch: "release/v2".into(),
            ..req.clone()
        }),
        StaleBaseVerdict::Allow {
            reason: "non_default_target"
        }
    );
    assert!(matches!(
        stale_base_stop_check(&StaleBaseCheckRequest {
            host_has_stop_hook: false,
            ..req.clone()
        }),
        StaleBaseVerdict::Unknown { .. }
    ));

    // Fetch failure / unreachable remote fails open as Unknown.
    assert!(matches!(
        stale_base_stop_check(&StaleBaseCheckRequest {
            remote: "nonexistent-remote".into(),
            ..req
        }),
        StaleBaseVerdict::Unknown { .. }
    ));
}

fn setup_additive_rust_conflict() -> (tempfile::TempDir, PathBuf) {
    let root = tempdir().unwrap();
    let bare = root.path().join("origin.git");
    let work = root.path().join("work");
    let other = root.path().join("other");
    std::fs::create_dir_all(&bare).unwrap();
    run_git(&bare, &["init", "--bare", "-b", "main"]);

    run_git(
        root.path(),
        &["clone", bare.to_str().unwrap(), work.to_str().unwrap()],
    );
    let base = "use std::fmt;\n\nfn base() -> i32 {\n    0\n}\n";
    std::fs::write(work.join("shared.rs"), base).unwrap();
    run_git(&work, &["add", "shared.rs"]);
    run_git(&work, &["commit", "-m", "initial"]);
    run_git(&work, &["push", "-u", "origin", "main"]);

    // Feature branch appends a new import and function in the same region as main.
    run_git(&work, &["checkout", "-b", "feat/work"]);
    let feature = "use std::collections::BTreeSet;\nuse std::fmt;\n\nfn base() -> i32 {\n    0\n}\n\nfn from_feature() -> i32 {\n    1\n}\n";
    std::fs::write(work.join("shared.rs"), feature).unwrap();
    run_git(&work, &["commit", "-am", "feature addition"]);

    // Main branch appends a different import and function in the exact same lines.
    run_git(
        root.path(),
        &["clone", bare.to_str().unwrap(), other.to_str().unwrap()],
    );
    let main_src = "use std::fmt;\nuse std::path::PathBuf;\n\nfn base() -> i32 {\n    0\n}\n\nfn from_main() -> i32 {\n    2\n}\n";
    std::fs::write(other.join("shared.rs"), main_src).unwrap();
    run_git(&other, &["commit", "-am", "main addition"]);
    run_git(&other, &["push", "origin", "main"]);

    (root, work)
}

#[test]
fn additive_non_overlapping_rust_edits_auto_merge_cleanly() {
    let (_root, work) = setup_additive_rust_conflict();
    let req = base_req(&work);

    assert_eq!(stale_base_stop_check(&req), StaleBaseVerdict::AstAutoMerged);

    let merged = std::fs::read_to_string(work.join("shared.rs")).unwrap();
    assert!(merged.contains("use std::collections::BTreeSet;"));
    assert!(merged.contains("use std::fmt;"));
    assert!(merged.contains("use std::path::PathBuf;"));
    assert!(merged.contains("fn base() -> i32"));
    assert!(merged.contains("fn from_feature() -> i32"));
    assert!(merged.contains("fn from_main() -> i32"));
    assert!(!merged.contains("<<<<<<<"));

    let status = Command::new(system_git())
        .current_dir(&work)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(
        status.stdout.is_empty(),
        "working tree must be clean after auto-merge"
    );

    let subject = Command::new(system_git())
        .current_dir(&work)
        .args(["log", "-1", "--format=%s"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&subject.stdout).trim(),
        "Merge origin/main via commutative AST union"
    );

    // Merge commit has two parents (HEAD and origin/main).
    let parents = Command::new(system_git())
        .current_dir(&work)
        .args(["rev-list", "--parents", "-n", "1", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&parents.stdout)
            .split_whitespace()
            .count(),
        3
    );
}

#[test]
fn dirty_tracked_worktree_skips_ast_auto_merge_and_refuses() {
    let (_root, work) = setup_additive_rust_conflict();
    let req = base_req(&work);

    let dirty = "// uncommitted local edit\nfn local_wip() {}\n";
    std::fs::write(work.join("shared.rs"), dirty).unwrap();

    let verdict = stale_base_stop_check(&req);
    assert!(
        matches!(verdict, StaleBaseVerdict::Refuse { .. }),
        "dirty tracked worktree must refuse without auto-merging, got {verdict:?}"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("shared.rs")).unwrap(),
        dirty
    );
    assert!(!work.join(".git/MERGE_HEAD").exists());
}

fn setup_diverged_file(
    filename: &str,
    base_src: &str,
    feature_src: &str,
    main_src: &str,
) -> (tempfile::TempDir, PathBuf) {
    let root = tempdir().unwrap();
    let bare = root.path().join("origin.git");
    let work = root.path().join("work");
    let other = root.path().join("other");
    std::fs::create_dir_all(&bare).unwrap();
    run_git(&bare, &["init", "--bare", "-b", "main"]);
    run_git(
        root.path(),
        &["clone", bare.to_str().unwrap(), work.to_str().unwrap()],
    );
    std::fs::write(work.join(filename), base_src).unwrap();
    run_git(&work, &["add", filename]);
    run_git(&work, &["commit", "-m", "initial"]);
    run_git(&work, &["push", "-u", "origin", "main"]);

    run_git(&work, &["checkout", "-b", "feat/work"]);
    std::fs::write(work.join(filename), feature_src).unwrap();
    run_git(&work, &["commit", "-am", "feature edit"]);

    run_git(
        root.path(),
        &["clone", bare.to_str().unwrap(), other.to_str().unwrap()],
    );
    std::fs::write(other.join(filename), main_src).unwrap();
    run_git(&other, &["commit", "-am", "main edit"]);
    run_git(&other, &["push", "origin", "main"]);
    (root, work)
}

#[test]
fn multiline_ts_and_rust_imports_auto_merge_and_duplicate_bindings_refuse() {
    let ts_base = "import {\n  join,\n} from 'node:path';\n\nexport function baseFn(): string {\n  return join('a', 'b');\n}\n";
    let ts_feat = "import {\n  join,\n  resolve,\n} from 'node:path';\n\nexport function baseFn(): string {\n  return join('a', 'b');\n}\n\nexport function fromFeat(): string {\n  return resolve('a');\n}\n";
    let ts_main = "import {\n  join,\n  posix,\n} from 'node:path';\n\nexport function baseFn(): string {\n  return join('a', 'b');\n}\n\nexport function fromMain(): string {\n  return posix.join('x', 'y');\n}\n";
    let (_r_ts, work_ts) = setup_diverged_file("shared.ts", ts_base, ts_feat, ts_main);
    assert_eq!(
        stale_base_stop_check(&base_req(&work_ts)),
        StaleBaseVerdict::AstAutoMerged
    );
    let merged_ts = std::fs::read_to_string(work_ts.join("shared.ts")).unwrap();
    assert!(merged_ts.contains("import { join, posix, resolve } from 'node:path';"));
    assert!(merged_ts.contains("export function fromFeat()"));
    assert!(merged_ts.contains("export function fromMain()"));
    assert!(!merged_ts.contains("<<<<<<<"));

    let rs_base = "use std::fmt::{\n    Display,\n};\n\npub fn base() -> i32 {\n    1\n}\n";
    let rs_feat = "use std::fmt::{\n    Debug,\n    Display,\n};\n\npub fn base() -> i32 {\n    1\n}\n\npub fn feat_fn() -> i32 {\n    2\n}\n";
    let rs_main = "use std::fmt::{\n    Display,\n    Formatter,\n};\n\npub fn base() -> i32 {\n    1\n}\n\npub fn main_fn() -> i32 {\n    3\n}\n";
    let (_r_rs, work_rs) = setup_diverged_file("shared.rs", rs_base, rs_feat, rs_main);
    assert_eq!(
        stale_base_stop_check(&base_req(&work_rs)),
        StaleBaseVerdict::AstAutoMerged
    );
    let merged_rs = std::fs::read_to_string(work_rs.join("shared.rs")).unwrap();
    assert!(merged_rs.contains("use std::fmt::{Debug, Display, Formatter};"));
    assert!(merged_rs.contains("pub fn feat_fn()"));
    assert!(merged_rs.contains("pub fn main_fn()"));

    // Conflicting duplicate binding across different modules must refuse fail-closed.
    let c_base = "export function keep(): number {\n  return 1;\n}\n";
    let c_feat =
        "import {\n  parse,\n} from './a';\n\nexport function keep(): number {\n  return 1;\n}\n";
    let c_main =
        "import {\n  parse,\n} from './b';\n\nexport function keep(): number {\n  return 1;\n}\n";
    let (_r_c, work_c) = setup_diverged_file("conflict.ts", c_base, c_feat, c_main);
    let verdict = stale_base_stop_check(&base_req(&work_c));
    assert!(
        matches!(verdict, StaleBaseVerdict::Refuse { ref conflicted_paths, .. } if conflicted_paths == &vec!["conflict.ts".to_string()]),
        "duplicate import binding must refuse fail-closed, got {verdict:?}"
    );
}

#[test]
fn typescript_named_imports_auto_merge_and_conflicting_bindings_fail_closed() {
    let base = "import { join } from 'node:path';\n\nexport function baseFn(): string {\n  return join('a', 'b');\n}\n";
    let feature = "import { createHash } from 'node:crypto';\nimport { join } from 'node:path';\n\nexport function baseFn(): string {\n  return join('a', 'b');\n}\n\nexport function fromFeature(): string {\n  return createHash('sha256').digest('hex');\n}\n";
    let main_src = "import { join, posix } from 'node:path';\n\nexport function baseFn(): string {\n  return join('a', 'b');\n}\n\nexport function fromMain(): string {\n  return posix.join('x', 'y');\n}\n";

    let (_root, work) = setup_diverged_file("shared.ts", base, feature, main_src);
    assert_eq!(
        stale_base_stop_check(&base_req(&work)),
        StaleBaseVerdict::AstAutoMerged
    );
    let merged = std::fs::read_to_string(work.join("shared.ts")).unwrap();
    assert!(merged.contains("import { createHash } from 'node:crypto';"));
    assert!(merged.contains("import { join, posix } from 'node:path';"));
    assert!(merged.contains("export function fromFeature()"));
    assert!(merged.contains("export function fromMain()"));
    assert!(!merged.contains("<<<<<<<"));

    // Conflicting local binding (`parse` from two different modules) must fail closed.
    let c_base = "export function keep(): number {\n  return 1;\n}\n";
    let c_feat = "import { parse } from 'a';\n\nexport function keep(): number {\n  return 1;\n}\n\nexport function f1(): unknown {\n  return parse('x');\n}\n";
    let c_main = "import { parse } from 'b';\n\nexport function keep(): number {\n  return 1;\n}\n\nexport function f2(): unknown {\n  return parse('y');\n}\n";
    let (_c_root, c_work) = setup_diverged_file("conflict.ts", c_base, c_feat, c_main);
    let verdict = stale_base_stop_check(&base_req(&c_work));
    assert!(
        matches!(verdict, StaleBaseVerdict::Refuse { ref conflicted_paths, .. } if conflicted_paths == &vec!["conflict.ts".to_string()]),
        "conflicting same-name named imports must refuse, got {verdict:?}"
    );
}

#[test]
fn rust_lifetime_signatures_and_grouped_imports_auto_merge_cleanly() {
    let base = "use std::fmt::{Display, Formatter};\n\npub fn first<'a>(s: &'a str) -> &'a str {\n    s\n}\n";
    let feature = "use std::collections::{BTreeMap, BTreeSet};\nuse std::fmt::{Display, Formatter};\n\npub fn first<'a>(s: &'a str) -> &'a str {\n    s\n}\n\npub fn second<'a>(s: &'a str) -> &'a str {\n    s\n}\n";
    let main_src = "use std::fmt::{Display, Formatter};\nuse std::path::{Path, PathBuf};\n\npub fn first<'a>(s: &'a str) -> &'a str {\n    s\n}\n\npub fn third<'a>(s: &'a str) -> &'a str {\n    s\n}\n";

    let (_root, work) = setup_diverged_file("lifetimes.rs", base, feature, main_src);
    assert_eq!(
        stale_base_stop_check(&base_req(&work)),
        StaleBaseVerdict::AstAutoMerged
    );
    let merged = std::fs::read_to_string(work.join("lifetimes.rs")).unwrap();
    assert!(merged.contains("use std::collections::{BTreeMap, BTreeSet};"));
    assert!(merged.contains("use std::path::{Path, PathBuf};"));
    assert!(merged.contains("pub fn first<'a>(s: &'a str) -> &'a str"));
    assert!(merged.contains("pub fn second<'a>(s: &'a str) -> &'a str"));
    assert!(merged.contains("pub fn third<'a>(s: &'a str) -> &'a str"));
    assert!(!merged.contains("<<<<<<<"));
}

#[test]
fn python_additive_edits_auto_merge_and_pass_python_unittest() {
    let base = "\
from math import (
    floor,
)

def base_val(x: float) -> int:
    return floor(x)
";
    let feature = "\
import json
from math import (
    ceil,
    floor,
)

def base_val(x: float) -> int:
    return floor(x)

def from_feature(x: float) -> str:
    return json.dumps(ceil(x))
";
    let main_src = "\
from math import (
    floor,
    isqrt,
)

def base_val(x: float) -> int:
    return floor(x)

class FromMain:
    def root(self, n: int) -> int:
        return isqrt(n)
";
    let (_root, work) = setup_diverged_file("calc.py", base, feature, main_src);
    assert_eq!(
        stale_base_stop_check(&base_req(&work)),
        StaleBaseVerdict::AstAutoMerged
    );
    let merged = std::fs::read_to_string(work.join("calc.py")).unwrap();
    assert!(!merged.contains("<<<<<<<"));
    assert!(merged.contains("import json"));
    assert!(merged.contains("def from_feature("));
    assert!(merged.contains("class FromMain:"));

    // Verify the merged Python module is syntactically valid and executes cleanly under python3.
    if let Ok(out) = Command::new("python3")
        .current_dir(&work)
        .args([
            "-c",
            concat!(
                "import calc, unittest\n",
                "class T(unittest.TestCase):\n",
                "    def test_merged(self):\n",
                "        self.assertEqual(calc.base_val(2.9), 2)\n",
                "        self.assertEqual(calc.from_feature(2.1), '3')\n",
                "        self.assertEqual(calc.FromMain().root(16), 4)\n",
                "unittest.main(exit=True)\n",
            ),
        ])
        .output()
    {
        assert!(
            out.status.success(),
            "merged calc.py failed python3 unittest: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Conflicting Python duplicate import binding must refuse fail-closed.
    let c_base = "def keep():\n    return 1\n";
    let c_feat = "from a import parse\n\ndef keep():\n    return 1\n";
    let c_main = "from b import parse\n\ndef keep():\n    return 1\n";
    let (_r_c, work_c) = setup_diverged_file("conflict.py", c_base, c_feat, c_main);
    let verdict = stale_base_stop_check(&base_req(&work_c));
    assert!(
        matches!(verdict, StaleBaseVerdict::Refuse { ref conflicted_paths, .. } if conflicted_paths == &vec!["conflict.py".to_string()]),
        "duplicate Python import binding must refuse fail-closed, got {verdict:?}"
    );
}
