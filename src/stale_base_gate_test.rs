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

    // Off by default until opted in.
    assert!(!stale_base_gate_enabled(&work));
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
