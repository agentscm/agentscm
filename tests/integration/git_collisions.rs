#![cfg(unix)]
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

fn git_path() -> PathBuf {
    let path = PathBuf::from(
        std::env::var("AGENTSCM_TEST_GIT").unwrap_or_else(|_| "/usr/bin/git".to_owned()),
    );
    assert!(
        path.exists(),
        "set AGENTSCM_TEST_GIT to an absolute git path"
    );
    path
}

/// Every git call the fixtures make carries this: a commit can start background
/// maintenance or auto gc, which outlives the call and writes `.git/objects`
/// (for example `maintenance.lock`) while a test compares repository states.
const NO_MAINTENANCE: [&str; 4] = ["-c", "gc.auto=0", "-c", "maintenance.auto=false"];

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new(git_path())
        .current_dir(dir)
        .args(NO_MAINTENANCE)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
}

fn commit_file(dir: &Path, branch: &str, file: &str, text: &str) {
    fs::write(dir.join(file), text).unwrap();
    git(dir, &["commit", "-qam", branch]);
}

fn run(repo: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .arg("collisions")
        .arg("--git")
        .arg(git_path())
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .env("PATH", "")
        .output()
        .unwrap()
}

fn report(repo: &Path, args: &[&str]) -> Value {
    let out = run(repo, args);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    value["collisions"].clone()
}

fn pairs(report: &Value) -> Vec<(String, String, String)> {
    report["collisions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let items = c["items"].as_array().unwrap();
            (
                c["level"].as_str().unwrap().to_owned(),
                items[0].as_str().unwrap().to_owned(),
                items[1].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn reports_same_file_conflict_and_dirty_worktree_collisions() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("f"), "1\n2\n3\n4\n5\n6\n7\n").unwrap();
    fs::write(repo.join("h"), "1\n2\n3\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    // Same file, different lines: Git merges these cleanly.
    for (branch, text) in [
        ("feat-a", "A\n2\n3\n4\n5\n6\n7\n"),
        ("feat-b", "1\n2\n3\n4\n5\n6\nB\n"),
    ] {
        git(&repo, &["checkout", "-q", "-b", branch, "main"]);
        commit_file(&repo, branch, "f", text);
    }
    // Stacked on feat-a: one line of work, not a collision with feat-a.
    git(&repo, &["checkout", "-q", "-b", "feat-a2", "feat-a"]);
    commit_file(&repo, "feat-a2", "f", "A\n2\nA2\n4\n5\n6\n7\n");
    // Same line changed two ways: Git reports a conflict.
    for (branch, text) in [("feat-c", "1\nC\n3\n"), ("feat-d", "1\nD\n3\n")] {
        git(&repo, &["checkout", "-q", "-b", branch, "main"]);
        commit_file(&repo, branch, "h", text);
    }
    // A file on one side and a directory of the same name on the other: no equal path.
    git(&repo, &["checkout", "-q", "-b", "feat-e", "main"]);
    fs::write(repo.join("d"), "file\n").unwrap();
    git(&repo, &["add", "d"]);
    git(&repo, &["commit", "-qm", "feat-e"]);
    git(&repo, &["checkout", "-q", "-b", "feat-f", "main"]);
    fs::create_dir(repo.join("d")).unwrap();
    fs::write(repo.join("d/x"), "x\n").unwrap();
    git(&repo, &["add", "d"]);
    git(&repo, &["commit", "-qm", "feat-f"]);
    git(&repo, &["checkout", "-q", "main"]);
    // An agent that has not committed yet, in a linked worktree.
    let other = dir.path().join("other");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wip",
            other.to_str().unwrap(),
        ],
    );
    fs::write(other.join("f"), "1\n2\n3\n4\nWIP\n6\n7\n").unwrap();
    fs::write(other.join("untracked.txt"), "x").unwrap();

    let committed = report(&repo, &[]);
    assert_eq!(committed["base"]["name"], "main");
    assert_eq!(
        pairs(&committed),
        [
            ("conflict".into(), "feat-c".into(), "feat-d".into()),
            ("conflict".into(), "feat-e".into(), "feat-f".into()),
            ("same-file".into(), "feat-a".into(), "feat-b".into()),
            ("same-file".into(), "feat-a2".into(), "feat-b".into()),
        ]
    );
    let conflict = &committed["collisions"][0];
    assert_eq!(conflict["git_merge"]["conflicted_paths"][0], "h");
    assert_eq!(conflict["shared_paths"][0], "h");
    assert_eq!(committed["collisions"][2]["git_merge"]["result"], "clean");
    assert!(
        committed["notes"][0]
            .as_str()
            .unwrap()
            .contains("not proof")
    );

    let all = report(&repo, &["--worktrees"]);
    let wip = format!("worktree:{}", other.canonicalize().unwrap().display());
    let found = pairs(&all);
    assert_eq!(found.len(), 7, "{found:?}");
    assert!(found.contains(&("same-file".into(), "feat-a".into(), wip.clone())));
    assert!(found.contains(&("same-file".into(), "feat-b".into(), wip.clone())));
    let against_wip = &all["collisions"][3]["git_merge"];
    assert_eq!(all["collisions"][3]["items"][1], wip.as_str());
    assert_eq!(against_wip["result"], "not-evaluated");
    // The untracked file is a change but collides with nothing.
    let item = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == wip.as_str());
    assert_eq!(item.unwrap()["paths_total"], 2);

    let narrowed = report(&repo, &["--refs", "feat-c", "feat-d"]);
    assert_eq!(pairs(&narrowed).len(), 1);
}

#[test]
fn rejects_option_like_and_unknown_refs() {
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "base"]);
    for args in [
        vec!["--base=--output=x"],
        vec!["--refs=--all"],
        vec!["--refs", "no-such-branch"],
    ] {
        let out = run(dir.path(), &args);
        assert!(!out.status.success(), "{args:?}");
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(error["ok"], false);
    }
    assert!(!dir.path().join("x").exists());
}

#[test]
fn reports_git_too_old_instead_of_guessing() {
    let dir = TempDir::new().unwrap();
    let fake = dir.path().join("git");
    fs::write(&fake, "#!/bin/sh\necho 'git version 2.30.0'\n").unwrap();
    fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .args(["collisions", "--git"])
        .arg(&fake)
        .arg("--git-dir")
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert!(error["error"].as_str().unwrap().contains("2.43"));
}

fn conflicting_repo(dir: &Path) -> PathBuf {
    let repo = dir.join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("h"), "1\n2\n3\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    for (branch, text) in [("feat-c", "1\nC\n3\n"), ("feat-d", "1\nD\n3\n")] {
        git(&repo, &["checkout", "-q", "-b", branch, "main"]);
        commit_file(&repo, branch, "h", text);
    }
    git(&repo, &["checkout", "-q", "main"]);
    repo
}

fn request(repo: PathBuf, git: PathBuf) -> agentscm::git_collisions::Request {
    agentscm::git_collisions::Request {
        git,
        repository: repo,
        base: Some("main".into()),
        refs: vec![],
        worktrees: false,
        active_days: None,
        include_merged: false,
        deadline: None,
        max_bytes: None,
        merge_order: false,
    }
}

/// main plus: `ff` (merged by ancestry), `squashed` (same change as one commit on main),
/// `rebased` (cherry-picked onto main) and two live branches that conflict on `h`.
fn merged_repo(root: &Path) -> PathBuf {
    let repo = root.join("merged");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    for (name, text) in [("a", "a\n"), ("b", "b\n"), ("c", "c\n"), ("h", "1\n2\n3\n")] {
        fs::write(repo.join(name), text).unwrap();
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    for (branch, file, text) in [
        ("ff", "a", "ff\n"),
        ("squashed", "b", "sq\n"),
        ("rebased", "c", "rb\n"),
    ] {
        git(&repo, &["checkout", "-q", "-b", branch, "main"]);
        commit_file(&repo, branch, file, text);
        git(&repo, &["checkout", "-q", "main"]);
    }
    git(&repo, &["merge", "-q", "--ff-only", "ff"]);
    // The squash and the rebase land on main as different commits with the same changes.
    git(&repo, &["checkout", "-q", "squashed", "--", "b"]);
    git(&repo, &["commit", "-qm", "squash squashed"]);
    git(&repo, &["cherry-pick", "rebased"]);
    for (branch, text) in [("live-x", "1\nX\n3\n"), ("live-y", "1\nY\n3\n")] {
        git(&repo, &["checkout", "-q", "-b", branch, "main"]);
        commit_file(&repo, branch, "h", text);
        git(&repo, &["checkout", "-q", "main"]);
    }
    repo
}

#[test]
fn branches_the_base_already_has_are_skipped_and_counted() {
    let dir = TempDir::new().unwrap();
    let repo = merged_repo(dir.path());
    let ids = |report: &Value| -> Vec<String> {
        report["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let mut req = request(repo, git_path());
    let default = collisions(&req);
    assert_eq!(ids(&default), ["live-x", "live-y"]);
    // ff (ancestry), squashed (squash merge) and rebased (cherry-pick) are left out and counted.
    assert_eq!(default["merged_refs_excluded"], 3);
    assert_eq!(default["inactive_refs_excluded"], 0);

    req.include_merged = true;
    let all = collisions(&req);
    assert_eq!(ids(&all), ["live-x", "live-y", "rebased", "squashed"]);
    // Ancestry-merged branches have nothing to compare and stay out; the field is not counted.
    assert_eq!(all["merged_refs_excluded"], 0);

    // Naming a ref asks for it, merged or not.
    req.include_merged = false;
    req.refs = vec!["squashed".into(), "live-x".into()];
    assert_eq!(ids(&collisions(&req)), ["live-x", "squashed"]);
}

#[test]
fn a_squash_merge_is_found_even_after_later_edits_to_the_same_file() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("squash");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let lines = |a: &str, b: &str, c: &str| {
        format!("{a}\nm1\nm2\nm3\nm4\nm5\nm6\nm7\n{b}\nm8\nm9\nm10\nm11\nm12\n{c}\n")
    };
    fs::write(repo.join("d"), lines("a", "b", "c")).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    // Two commits on the branch, squashed into one on main, then main edits the file again.
    git(&repo, &["checkout", "-q", "-b", "feature", "main"]);
    commit_file(&repo, "one", "d", &lines("A", "b", "c"));
    commit_file(&repo, "two", "d", &lines("A", "B", "c"));
    git(&repo, &["checkout", "-q", "main"]);
    fs::write(repo.join("d"), lines("A", "B", "c")).unwrap();
    git(&repo, &["commit", "-qam", "squash feature (#1)"]);
    commit_file(&repo, "later", "d", &lines("A", "B", "C"));
    let req = request(repo, git_path());
    let report = collisions(&req);
    assert!(report["items"].as_array().unwrap().is_empty());
    assert_eq!(report["merged_refs_excluded"], 1);
}

/// The base's patch IDs are computed once and shared: branches forked at different points
/// search overlapping ranges of it, and each squash is still found.
#[test]
fn squash_merges_of_branches_forked_at_different_points_are_all_found() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("squashes");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let lines = |a: &str, b: &str| format!("{a}\n1\n2\n3\n4\n5\n6\n7\n8\n9\n{b}\n");
    fs::write(repo.join("d"), lines("a", "z")).unwrap();
    fs::write(repo.join("e"), lines("a", "z")).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    git(&repo, &["checkout", "-q", "-b", "early", "main"]);
    commit_file(&repo, "early", "d", &lines("A", "z"));
    git(&repo, &["checkout", "-q", "main"]);
    fs::write(repo.join("f"), "f\n").unwrap();
    git(&repo, &["add", "f"]);
    git(&repo, &["commit", "-qm", "unrelated"]);
    git(&repo, &["checkout", "-q", "-b", "late", "main"]);
    commit_file(&repo, "late", "e", &lines("A", "z"));
    git(&repo, &["checkout", "-q", "-b", "live", "main"]);
    commit_file(&repo, "live", "e", &lines("a", "LIVE"));
    git(&repo, &["checkout", "-q", "main"]);
    // Each lands as a squash, then main edits both files again so their content differs.
    git(&repo, &["checkout", "-q", "late", "--", "e"]);
    git(&repo, &["commit", "-qm", "squash late (#2)"]);
    git(&repo, &["checkout", "-q", "early", "--", "d"]);
    git(&repo, &["commit", "-qm", "squash early (#1)"]);
    fs::write(repo.join("d"), lines("A", "Z")).unwrap();
    fs::write(repo.join("e"), lines("A", "Y")).unwrap();
    git(&repo, &["commit", "-qam", "later"]);
    let report = collisions(&request(repo, git_path()));
    let ids: Vec<&str> = report["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["live"]);
    assert_eq!(report["merged_refs_excluded"], 2);
}

#[test]
fn a_multi_commit_rebase_merge_is_found_even_after_later_edits() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("rebase");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let text = |a: &str, b: &str| format!("{a}\n1\n2\n3\n4\n5\n6\n7\n8\n9\n{b}\n");
    fs::write(repo.join("d"), text("a", "z")).unwrap();
    fs::write(repo.join("e"), "e\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    git(&repo, &["checkout", "-q", "-b", "feature", "main"]);
    commit_file(&repo, "one", "d", &text("A", "z"));
    commit_file(&repo, "two", "e", "E\n");
    git(&repo, &["checkout", "-q", "main"]);
    // Both commits land one by one, then main edits the same files again.
    git(&repo, &["cherry-pick", "feature~1", "feature"]);
    fs::write(repo.join("d"), text("A", "Z")).unwrap();
    fs::write(repo.join("e"), "EE\n").unwrap();
    git(&repo, &["commit", "-qam", "later"]);
    let report = collisions(&request(repo, git_path()));
    assert!(report["items"].as_array().unwrap().is_empty());
    assert_eq!(report["merged_refs_excluded"], 1);
}

#[test]
fn a_branch_whose_files_the_base_reached_another_way_is_found() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("same-content");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("f"), "o\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    git(&repo, &["checkout", "-q", "-b", "feature", "main"]);
    commit_file(&repo, "feature", "f", "X\n");
    git(&repo, &["checkout", "-q", "main"]);
    // Main gets to the same file content in two steps, so no commit has the branch's patch.
    commit_file(&repo, "step1", "f", "Y\n");
    commit_file(&repo, "step2", "f", "X\n");
    let report = collisions(&request(repo, git_path()));
    assert!(report["items"].as_array().unwrap().is_empty());
    assert_eq!(report["merged_refs_excluded"], 1);
}

#[test]
fn a_branch_with_work_the_base_lacks_is_not_called_merged() {
    let dir = TempDir::new().unwrap();
    let repo = merged_repo(dir.path());
    // Same file as the squashed branch, but with content main does not have.
    git(&repo, &["checkout", "-q", "-b", "more", "main"]);
    commit_file(&repo, "more", "b", "different\n");
    git(&repo, &["checkout", "-q", "main"]);
    let report = collisions(&request(repo, git_path()));
    let ids: Vec<&str> = report["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["live-x", "live-y", "more"]);
}

#[test]
fn output_budget_truncates_with_marker() {
    let dir = TempDir::new().unwrap();
    let mut req = request(conflicting_repo(dir.path()), git_path());
    let full = agentscm::git_collisions::collisions(&req).unwrap();
    assert!(full["truncated"].is_null());
    assert!(!full["collisions"].as_array().unwrap().is_empty());

    req.max_bytes = Some(1);
    let cut = agentscm::git_collisions::collisions(&req).unwrap();
    assert_eq!(cut["truncated"], "output");
    assert!(cut["collisions"].as_array().unwrap().is_empty());
}

#[test]
fn deadline_truncates_with_marker() {
    let dir = TempDir::new().unwrap();
    let repo = conflicting_repo(dir.path());
    // The Git layer clears the environment, so the wrapper uses absolute paths.
    let wrapper = dir.path().join("git-wrapper");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = merge-tree ] && exec /bin/sleep 30; done\nexec {} \"$@\"\n",
            git_path().display()
        ),
    )
    .unwrap();
    fs::set_permissions(
        &wrapper,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let mut req = request(repo, wrapper);
    req.deadline = Some(std::time::Instant::now() + std::time::Duration::from_secs(10));

    let start = std::time::Instant::now();
    let report = agentscm::git_collisions::collisions(&req).unwrap();
    assert_eq!(report["truncated"], "deadline");
    assert!(start.elapsed() < std::time::Duration::from_secs(25));
}

/// `x` and `z` each conflict with `y`, `w` shares nothing, and `s` conflicts with `x`,
/// `y` and with main, which moved after `s` forked. Counting `s`'s pairs in the search
/// would give `x` a new head too.
fn merge_order_repo(dir: &Path) -> PathBuf {
    let repo = dir.join("order");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    for file in ["f", "g", "h", "u"] {
        fs::write(repo.join(file), "1\n2\n3\n").unwrap();
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    for (branch, edits) in [
        ("s", &[("h", "1\nS\n3\n"), ("f", "1\nS\n3\n")][..]),
        ("w", &[("u", "1\nW\n3\n")]),
        ("x", &[("f", "1\nX\n3\n")]),
        ("y", &[("f", "1\nY\n3\n"), ("g", "1\nY\n3\n")]),
        ("z", &[("g", "1\nZ\n3\n")]),
    ] {
        git(&repo, &["checkout", "-q", "-b", branch, "main"]);
        for (file, text) in edits {
            commit_file(&repo, branch, file, text);
        }
    }
    git(&repo, &["checkout", "-q", "main"]);
    commit_file(&repo, "main", "h", "1\nM\n3\n");
    repo
}

#[test]
fn merge_order_gives_new_heads_to_the_fewest_branches() {
    let dir = TempDir::new().unwrap();
    let repo = merge_order_repo(dir.path());
    assert!(report(&repo, &["--json"]).get("merge_order").is_none());

    let order = &report(&repo, &["--json", "--merge-order"])["merge_order"];
    assert_eq!(
        *order,
        serde_json::json!({"complete": true, "merge_first": ["w", "x", "z"], "new_head_first": [
            {"id": "s", "conflicts_with": ["x", "y"], "base_conflicted_paths": ["h"]},
            {"id": "y", "conflicts_with": ["s", "x", "z"], "base_conflicted_paths": []},
        ]})
    );
    let text = String::from_utf8(run(&repo, &["--text", "--merge-order"]).stdout).unwrap();
    assert!(
        text.contains(
            "Merge order (2 branches need a new head):\n  First, in any order: w, x, z\n  Then, one at a time, update from the base and merge:\n    s   conflicts with main in h; conflicts with x, y\n    y   conflicts with s, x, z\n"
        ),
        "{text}"
    );
}

#[test]
fn merge_order_breaks_ties_by_name_and_refuses_a_partial_scan() {
    let dir = TempDir::new().unwrap();
    let mut req = request(conflicting_repo(dir.path()), git_path());
    req.merge_order = true;
    let order = &collisions(&req)["merge_order"];
    assert_eq!(order["merge_first"], serde_json::json!(["feat-c"]));
    assert_eq!(order["new_head_first"][0]["id"], "feat-d");

    req.max_bytes = Some(1);
    assert_eq!(
        collisions(&req)["merge_order"],
        serde_json::json!({"complete": false, "reason": "the scan stopped early"})
    );
}

#[test]
fn merge_order_lets_the_branch_that_started_first_merge_first() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("h"), "1\n2\n3\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    // `feat-z` sorts later but started a day before `feat-a`.
    for (branch, text, date) in [
        ("feat-a", "1\nA\n3\n", "@1700086400"),
        ("feat-z", "1\nZ\n3\n", "@1700000000"),
    ] {
        git(&repo, &["checkout", "-q", "-b", branch, "main"]);
        fs::write(repo.join("h"), text).unwrap();
        git(&repo, &["commit", "-qam", branch, "--date", date]);
    }
    git(&repo, &["checkout", "-q", "main"]);
    let mut req = request(repo, git_path());
    req.merge_order = true;
    let order = &collisions(&req)["merge_order"];
    assert_eq!(order["merge_first"], serde_json::json!(["feat-z"]));
    assert_eq!(order["new_head_first"][0]["id"], "feat-a");
}

#[test]
fn active_days_skips_and_counts_stale_branches() {
    let dir = TempDir::new().unwrap();
    let repo = conflicting_repo(dir.path());
    git(&repo, &["checkout", "-q", "-b", "stale", "main"]);
    fs::write(repo.join("h"), "1\nS\n3\n").unwrap();
    let out = Command::new(git_path())
        .current_dir(&repo)
        .args(NO_MAINTENANCE)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false", "commit", "-qam", "stale"])
        .env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")
        .output()
        .unwrap();
    assert!(out.status.success());
    git(&repo, &["checkout", "-q", "main"]);

    let mut req = request(repo, git_path());
    assert_eq!(collisions(&req)["inactive_refs_excluded"], 0);
    req.active_days = Some(14);
    let recent = collisions(&req);
    assert_eq!(recent["active_days"], 14);
    assert_eq!(recent["inactive_refs_excluded"], 1);
    assert!(
        recent["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["id"] != "stale")
    );
}

fn collisions(req: &agentscm::git_collisions::Request) -> Value {
    agentscm::git_collisions::collisions(req).unwrap()
}

#[test]
fn text_flag_prints_a_report_and_json_keeps_its_shape() {
    let dir = TempDir::new().unwrap();
    let repo = conflicting_repo(dir.path());
    let text = run(&repo, &["--text"]);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.starts_with(
        "Checked 2 branches/worktrees against main · 1 pair touches the same files · 1 would conflict in git\n"
    ));
    assert!(text.contains("feat-c  ↔  feat-d   h\n"));

    let json = run(&repo, &["--json"]);
    assert!(json.status.success());
    let value: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(pairs(&value["collisions"]).len(), 1);
    // Piped output without a flag is the same JSON.
    assert_eq!(json.stdout, run(&repo, &[]).stdout);
    let both = run(&repo, &["--json", "--text"]);
    assert!(!both.status.success());
}

#[test]
fn text_mode_reports_a_bad_base_as_one_plain_line() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
    let out = run(&repo, &["--text", "--base", "no-such-ref"]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(
        !err.trim_start().starts_with('{') && err.trim().lines().count() == 1,
        "{err}"
    );
}

fn advisory(repo: &Path) -> agentscm::git_collisions::AdvisorySnapshot {
    agentscm::git_collisions::advisory_snapshot(
        &git_path(),
        repo,
        std::time::Instant::now() + std::time::Duration::from_secs(10),
    )
    .unwrap()
}

#[test]
fn durable_branch_advisory_survives_claim_lifetime_and_includes_dirty_peers() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("shared.rs"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    let peer = dir.path().join("peer");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "old-work",
            peer.to_str().unwrap(),
        ],
    );
    fs::write(peer.join("shared.rs"), "peer\n").unwrap();
    // A committed path remains visible long after any live claim TTL has elapsed.
    let out = Command::new(git_path())
        .current_dir(&peer)
        .args(NO_MAINTENANCE)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qam",
            "old work",
        ])
        .env("GIT_AUTHOR_DATE", "2020-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
        .output()
        .unwrap();
    assert!(out.status.success());
    let clean = advisory(&repo);
    assert!(clean.valid(clean.observed_at));
    assert_eq!(clean.touching("shared.rs").len(), 1);
    assert_eq!(clean.touching("shared.rs")[0].name, "old-work");
    assert!(clean.touching("shared.rs")[0].fork.is_some());
    assert_eq!(clean.touching("unrelated.rs").len(), 0);
    // The peer's own clean checkout does not collide with its own branch.
    assert!(advisory(&peer).touching("shared.rs").is_empty());
    fs::write(peer.join("shared.rs"), "dirty peer\n").unwrap();
    let dirty = advisory(&repo);
    assert!(
        dirty
            .touching("shared.rs")
            .iter()
            .any(|item| item.kind == "worktree")
    );
    assert!(
        dirty
            .touching("shared.rs")
            .iter()
            .any(|item| item.kind == "ref")
    );
    for path in [
        "../shared.rs",
        "/shared.rs",
        "a//b",
        "a/./b",
        "a\nfile",
        "a\\file",
    ] {
        assert!(dirty.touching(path).is_empty(), "{path:?}");
    }
    // A cache is historical: later peer paths do not silently become covered.
    fs::write(peer.join("later.rs"), "later\n").unwrap();
    assert!(dirty.touching("later.rs").is_empty());
    assert_eq!(advisory(&repo).touching("later.rs").len(), 1);
    assert!(!dirty.valid(dirty.observed_at + 4 * 60 * 60 + 1));
}

#[test]
fn branch_advisory_reports_unknown_base_and_honors_deadline() {
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "base"]);
    git(dir.path(), &["checkout", "-qb", "master"]);
    fs::write(dir.path().join("x"), "x").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "other base"]);
    assert!(
        agentscm::git_collisions::advisory_snapshot(
            &git_path(),
            dir.path(),
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .unwrap_err()
        .to_string()
        .contains("ambiguous")
    );
    assert!(
        agentscm::git_collisions::advisory_snapshot(
            &git_path(),
            dir.path(),
            std::time::Instant::now(),
        )
        .is_err()
    );
}

#[test]
fn branch_advisory_bounds_the_version_probe_and_rejects_non_utf8_paths() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let slow = dir.path().join("git");
    fs::write(&slow, "#!/bin/sh\nexec /bin/sleep 10\n").unwrap();
    fs::set_permissions(&slow, fs::Permissions::from_mode(0o700)).unwrap();
    let start = std::time::Instant::now();
    assert!(
        agentscm::git_collisions::advisory_snapshot(
            &slow,
            dir.path(),
            start + std::time::Duration::from_millis(50),
        )
        .is_err()
    );
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
    let peer = dir.path().join("peer");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "peer",
            peer.to_str().unwrap(),
        ],
    );
    // Some Unix filesystems reject invalid UTF-8 filenames. Feed the actual Git
    // status parser byte output through a wrapper so this boundary is exercised
    // on those filesystems too, while all other Git operations remain real.
    let invalid_status = dir.path().join("git-invalid-status");
    let real_git = git_path().to_string_lossy().replace('\'', "'\\''");
    fs::write(
        &invalid_status,
        format!(
            "#!/bin/sh\nfor arg do\n  if [ \"$arg\" = status ]; then\n    printf '?? bad\\377\\000?? valid.txt\\000'\n    exit 0\n  fi\ndone\nexec '{real_git}' \"$@\"\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&invalid_status, fs::Permissions::from_mode(0o700)).unwrap();
    let snapshot = agentscm::git_collisions::advisory_snapshot(
        &invalid_status,
        &repo,
        std::time::Instant::now() + std::time::Duration::from_secs(10),
    )
    .unwrap();
    assert!(snapshot.incomplete);
    assert_eq!(snapshot.peers.len(), 1);
    assert_eq!(snapshot.peers[0].kind, "worktree");
    assert_eq!(
        snapshot.peers[0].paths,
        std::collections::BTreeSet::from(["valid.txt".to_owned()])
    );
    assert_eq!(snapshot.touching("valid.txt").len(), 1);
    assert!(snapshot.touching("bad\u{fffd}").is_empty());
}

#[test]
fn branch_advisory_prioritizes_dirty_worktrees_and_newest_refs_under_cap() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("shared.rs"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    git(&repo, &["checkout", "-qb", "seed"]);
    commit_file(&repo, "seed", "shared.rs", "branch\n");
    let text = |args: &[&str]| {
        let out = Command::new(git_path())
            .current_dir(&repo)
            .args(NO_MAINTENANCE)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let tree = text(&["rev-parse", "seed^{tree}"]);
    let base = text(&["rev-parse", "main"]);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["branch", "-D", "seed"]);
    for index in 0..41 {
        let date = format!("2020-01-01T00:00:{index:02}Z");
        let out = Command::new(git_path())
            .current_dir(&repo)
            .args(NO_MAINTENANCE)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit-tree",
                &tree,
                "-p",
                &base,
                "-m",
                "branch",
            ])
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .output()
            .unwrap();
        assert!(out.status.success());
        let oid = String::from_utf8(out.stdout).unwrap();
        git(
            &repo,
            &[
                "update-ref",
                &format!("refs/heads/branch-{index:02}"),
                oid.trim(),
            ],
        );
    }
    let peer = dir.path().join("dirty-peer");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "dirty-peer",
            peer.to_str().unwrap(),
        ],
    );
    fs::write(peer.join("shared.rs"), "dirty\n").unwrap();
    let snapshot = advisory(&repo);
    assert!(snapshot.incomplete);
    assert!(snapshot.peers.len() <= 40);
    assert_eq!(snapshot.peers[0].kind, "worktree");
    assert!(snapshot.peers[0].paths.contains("shared.rs"));
    let refs: Vec<_> = snapshot
        .peers
        .iter()
        .filter(|peer| peer.kind == "ref")
        .collect();
    assert!(!refs.is_empty(), "at least the newest ref must be observed");
    // A deadline may stop this real-Git scan early, but every observed ref must
    // be a prefix of newest-first order after the dirty worktree takes priority.
    for (peer, index) in refs.iter().zip((2..=40).rev()) {
        assert_eq!(peer.name, format!("branch-{index:02}"));
    }
    assert!(!snapshot.peers.iter().any(|peer| peer.name == "branch-00"));
    assert_eq!(snapshot.touching("shared.rs")[0].kind, "worktree");
}

#[test]
fn branch_advisory_skips_own_status_without_changing_full_collision_scan() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("shared.rs"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    let peer = dir.path().join("peer");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "peer",
            peer.to_str().unwrap(),
        ],
    );
    fs::write(repo.join("shared.rs"), "own dirty\n").unwrap();
    fs::write(peer.join("shared.rs"), "peer dirty\n").unwrap();
    let status_log = dir.path().join("status-paths");
    let wrapper = dir.path().join("git-status-log");
    let real_git = git_path().to_string_lossy().replace('\'', "'\\''");
    let quoted_log = status_log.to_string_lossy().replace('\'', "'\\''");
    fs::write(&wrapper, format!(
        "#!/bin/sh\ncwd=\nprevious=\nstatus=\nfor arg do\n  if [ \"$previous\" = '-C' ]; then cwd=$arg; fi\n  if [ \"$arg\" = status ]; then status=1; fi\n  previous=$arg\ndone\nif [ \"$status\" = 1 ]; then printf '%s\\n' \"$cwd\" >> '{quoted_log}'; fi\nexec '{real_git}' \"$@\"\n"
    )).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let snapshot = agentscm::git_collisions::advisory_snapshot(
        &wrapper,
        &repo,
        std::time::Instant::now() + std::time::Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(snapshot.touching("shared.rs")[0].kind, "worktree");
    let checked: Vec<_> = fs::read_to_string(&status_log)
        .unwrap()
        .lines()
        .map(|path| PathBuf::from(path).canonicalize().unwrap())
        .collect();
    assert_eq!(checked, vec![peer.canonicalize().unwrap()]);
    // The explicit full collision command still includes the current dirty tree.
    let full = agentscm::git_collisions::collisions(&agentscm::git_collisions::Request {
        git: wrapper,
        repository: repo.clone(),
        base: Some("main".into()),
        refs: Vec::new(),
        worktrees: true,
        active_days: None,
        include_merged: false,
        deadline: Some(std::time::Instant::now() + std::time::Duration::from_secs(10)),
        max_bytes: None,
        merge_order: false,
    })
    .unwrap();
    assert_eq!(full["collisions"].as_array().unwrap().len(), 1);
    let checked: Vec<_> = fs::read_to_string(&status_log)
        .unwrap()
        .lines()
        .map(|path| PathBuf::from(path).canonicalize().unwrap())
        .collect();
    assert!(checked.contains(&repo.canonicalize().unwrap()));
}

/// Runs git as `author`, with author and committer dates `hours_ago` hours before now.
fn git_as(repo: &Path, author: &str, hours_ago: u64, args: &[&str]) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let date = format!("{} +0000", now - hours_ago * 3600);
    let email = format!("user.email={author}@example.invalid");
    let out = Command::new(git_path())
        .current_dir(repo)
        .args(NO_MAINTENANCE)
        .args(["-c", "user.name=t", "-c", &email])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
}

/// Commits `text` to `file` on the current branch as `author`, `hours_ago` hours before now.
fn land(repo: &Path, author: &str, hours_ago: u64, file: &str, text: &str) {
    let path = repo.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    git_as(repo, author, hours_ago, &["add", "."]);
    git_as(repo, author, hours_ago, &["commit", "-qm", file]);
}

fn history_repo(root: &Path) -> PathBuf {
    let repo = root.join("history");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    repo
}

fn history(repo: &Path, days: &str) -> Value {
    let out = run(repo, &["--history", days]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["ok"], true);
    value["history"].clone()
}

/// Commits, authors, overlaps and files.
fn totals(report: &Value) -> (u64, u64, u64, u64) {
    let number = |key: &str| report[key].as_u64().unwrap();
    (
        number("commits"),
        number("authors"),
        number("overlaps"),
        number("files"),
    )
}

fn history_text(repo: &Path, days: &str) -> String {
    let out = run(repo, &["--history", days, "--text"]);
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn history_finds_no_overlap_when_authors_change_different_files() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    land(&repo, "alice", 30, "src/a.rs", "1\n");
    land(&repo, "bob", 20, "src/b.rs", "1\n");
    // The same author changing a file again is not an overlap.
    land(&repo, "alice", 10, "src/a.rs", "2\n");
    let report = history(&repo, "30");
    assert_eq!(report["profile"], "agentscm-git-collisions-history/v1");
    assert_eq!(report["base"]["name"], "main");
    assert_eq!(totals(&report), (3, 2, 0, 0));
    assert_eq!(report["directories"], json!([]));
    assert_eq!(report["lower_bound"], true);
    assert_eq!(report["shallow"], false);
    let text = history_text(&repo, "30");
    assert!(
        text.starts_with(
            "Read 3 commits by 2 authors on main from the last 30 days · No overlaps found\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("Lower bound: a squash or rebase merge"),
        "{text}"
    );
}

#[test]
fn history_counts_an_overlap_under_its_top_directory() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    land(&repo, "alice", 200, "src/hub/a.rs", "1\n");
    // Ten hours after another author's change: an overlap.
    land(&repo, "bob", 190, "src/hub/a.rs", "2\n");
    // Ninety hours after the last change by anyone else: outside the 72-hour window.
    land(&repo, "carol", 100, "src/hub/a.rs", "3\n");
    let report = history(&repo, "30");
    assert_eq!(report["window_hours"], 72);
    assert_eq!(totals(&report), (3, 3, 1, 1));
    assert_eq!(
        report["directories"],
        json!([{"directory": "src", "overlaps": 1, "files": 1}])
    );
    let text = history_text(&repo, "30");
    assert!(
        text.contains(
            " · at least 1 overlap in 1 file\n\nBy top directory:\n  src   1 overlap in 1 file\n"
        ),
        "{text}"
    );

    // A file outside any directory is counted under (root); a second change by the first
    // author after another author's is a second overlap on the same file.
    land(&repo, "alice", 50, "README.md", "1\n");
    land(&repo, "bob", 40, "README.md", "2\n");
    land(&repo, "alice", 30, "README.md", "3\n");
    let report = history(&repo, "30");
    assert_eq!(
        report["directories"],
        json!([
            {"directory": "(root)", "overlaps": 2, "files": 1},
            {"directory": "src", "overlaps": 1, "files": 1}
        ])
    );
    assert_eq!(totals(&report), (6, 3, 3, 2));
}

#[test]
fn history_sees_a_squash_merge_only_as_one_commit_when_it_landed() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    land(&repo, "alice", 240, "lib/f", "a\n");
    // Bob works on the same file five and ten hours after alice, on a branch.
    git(&repo, &["checkout", "-q", "-b", "bob-work"]);
    land(&repo, "bob", 235, "lib/f", "a\nb1\n");
    land(&repo, "bob", 230, "lib/f", "a\nb1\nb2\n");
    // The squash lands 140 hours after alice's change, so the overlap in flight is not seen.
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["merge", "-q", "--squash", "bob-work"]);
    git_as(&repo, "bob", 100, &["commit", "-qm", "squash bob-work"]);
    let hidden = history(&repo, "30");
    assert_eq!(totals(&hidden), (2, 2, 0, 0));
    // A second squash that lands ten hours after the first is counted.
    git(&repo, &["checkout", "-q", "-b", "carol-work"]);
    land(&repo, "carol", 95, "lib/f", "a\nb1\nb2\nc\n");
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["merge", "-q", "--squash", "carol-work"]);
    git_as(&repo, "carol", 90, &["commit", "-qm", "squash carol-work"]);
    let seen = history(&repo, "30");
    assert_eq!(totals(&seen), (3, 3, 1, 1));
    assert_eq!(
        seen["directories"],
        json!([{"directory": "lib", "overlaps": 1, "files": 1}])
    );
}

#[test]
fn history_with_a_single_author_finds_no_overlaps() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    land(&repo, "alice", 30, "src/a.rs", "1\n");
    land(&repo, "alice", 20, "src/a.rs", "2\n");
    // The same email in another letter case is the same author.
    land(&repo, "Alice", 10, "src/a.rs", "3\n");
    let report = history(&repo, "7");
    assert_eq!(totals(&report), (3, 1, 0, 0));
    assert!(history_text(&repo, "7").starts_with(
        "Read 3 commits by 1 author on main from the last 7 days · No overlaps found\n"
    ));
}

#[test]
fn history_of_an_empty_period_reads_no_commits() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    // Two authors, one hour apart, a hundred days ago.
    land(&repo, "alice", 2401, "src/a.rs", "1\n");
    land(&repo, "bob", 2400, "src/a.rs", "2\n");
    let report = history(&repo, "30");
    assert_eq!(totals(&report), (0, 0, 0, 0));
    assert_eq!(report["directories"], json!([]));
    assert_eq!(
        history_text(&repo, "30"),
        "No commits reached main in the last 30 days; nothing to count.\n"
    );
    // A longer period reads them.
    assert_eq!(history(&repo, "365")["overlaps"], 1);
    assert_eq!(
        history_text(&repo, "1"),
        "No commits reached main in the last 1 day; nothing to count.\n"
    );
}

fn estimate(repo: &Path, days: &str) -> (Value, String) {
    let json = run(repo, &["--history", days, "--estimate"]);
    assert!(
        json.status.success(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    let value: Value = serde_json::from_slice(&json.stdout).unwrap();
    let text = run(repo, &["--history", days, "--estimate", "--text"]);
    assert!(text.status.success());
    (
        value["history"].clone(),
        String::from_utf8(text.stdout).unwrap(),
    )
}

const LINES: &str = "1\n2\n3\n4\n5\n6\n7\n8\n";

/// Starts `branch` at `from` and lands each `(author, hours_ago, text)` on `file` there.
fn branch(repo: &Path, name: &str, from: &str, file: &str, commits: &[(&str, u64, &str)]) {
    git(repo, &["checkout", "-q", "-b", name, from]);
    for (author, hours_ago, text) in commits {
        land(repo, author, *hours_ago, file, text);
    }
    git(repo, &["checkout", "-q", "main"]);
}

/// Merges `name` into main with a merge commit; a conflict is resolved by keeping main's side.
fn merge(repo: &Path, hours_ago: u64, name: &str) {
    git_as(
        repo,
        "merger",
        hours_ago,
        &["merge", "-q", "--no-ff", "-s", "ours", "--no-edit", name],
    );
}

fn n(e: &Value, key: &str) -> u64 {
    e[key].as_u64().unwrap()
}

fn line2(text: &str) -> String {
    format!("1\n{text}\n3\n4\n5\n6\n7\n8\n")
}

#[test]
fn estimate_prices_each_merge_that_conflicted_between_people_once() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    land(&repo, "alice", 300, "src/f", LINES);
    git(&repo, &["tag", "start"]);
    land(&repo, "alice", 50, "src/f", &line2("A"));
    // Bob's branch changes alice's line twice: its merge is one untangling, not two.
    branch(
        &repo,
        "bob",
        "start",
        "src/f",
        &[("bob", 46, &line2("B")), ("bob", 45, &line2("BB"))],
    );
    merge(&repo, 44, "bob");
    // Carol's branch changes a far line: its merge is clean.
    branch(
        &repo,
        "carol",
        "start",
        "src/f",
        &[("carol", 40, "1\n2\n3\n4\n5\n6\n7\nC\n")],
    );
    git_as(
        &repo,
        "merger",
        39,
        &["merge", "-q", "--no-ff", "--no-edit", "carol"],
    );
    let (report, text) = estimate(&repo, "30");
    let e = &report["estimate"];
    assert_eq!(
        (n(e, "merges"), n(e, "clean"), n(e, "conflicts")),
        (2, 1, 1)
    );
    assert_eq!((n(e, "minutes"), n(e, "capacity_usd")), (10, 20));
    assert!(text.contains("Repeated 2 merges with git merge-tree on each one's two parents: 1 merged cleanly, 1 conflicted between different authors"), "{text}");
    assert!(text.contains("Modeled    1 conflict × 10 min (low guess at untangling one conflicted merge by hand) = 10 min of delivery capacity."), "{text}");
    assert!(
        text.contains("At $120/h that is $20 of engineering time: capacity, not payroll"),
        "{text}"
    );
    // Without --estimate nothing is repeated or priced.
    assert!(history(&repo, "30").get("estimate").is_none());
}

#[test]
fn estimate_claims_nothing_for_linear_history_or_a_reverted_branch() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    // Strictly one after another: bob fixes alice's new line, then alice adds below it.
    land(&repo, "alice", 50, "src/f", "foo(1)\n");
    land(&repo, "bob", 49, "src/f", "foo(2)\n");
    land(&repo, "alice", 48, "src/f", "foo(2)\nbar\n");
    let (report, text) = estimate(&repo, "30");
    assert_eq!(n(&report["estimate"], "merges"), 0);
    assert!(
        text.contains("No merge commit reached the base in this period"),
        "{text}"
    );
    assert!(text.contains("Modeled    None found."), "{text}");
    assert!(!text.contains("$120/h"), "{text}");

    // Alice's branch is merged and then reverted before bob's branch on the same line lands:
    // bob's merge was clean, so nobody untangled anything.
    land(&repo, "alice", 40, "src/g", LINES);
    git(&repo, &["tag", "g"]);
    branch(&repo, "x", "g", "src/g", &[("alice", 30, &line2("X"))]);
    git_as(
        &repo,
        "merger",
        29,
        &["merge", "-q", "--no-ff", "--no-edit", "x"],
    );
    git_as(
        &repo,
        "carol",
        28,
        &["revert", "--no-edit", "-m", "1", "HEAD"],
    );
    branch(&repo, "y", "g", "src/g", &[("bob", 27, &line2("Y"))]);
    git_as(
        &repo,
        "merger",
        26,
        &["merge", "-q", "--no-ff", "--no-edit", "y"],
    );
    let (report, _) = estimate(&repo, "30");
    let e = &report["estimate"];
    assert_eq!(
        (n(e, "merges"), n(e, "clean"), n(e, "conflicts")),
        (2, 2, 0)
    );
}

#[test]
fn estimate_gives_no_time_to_one_author_on_both_sides() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    land(&repo, "alice", 300, "src/f", LINES);
    git(&repo, &["tag", "start"]);
    land(&repo, "alice", 50, "src/f", &line2("A"));
    // Carol touched the same file far from the conflict: still alice's own conflict.
    land(&repo, "carol", 48, "src/f", "1\nA\n3\n4\n5\n6\n7\nC\n");
    branch(
        &repo,
        "own",
        "start",
        "src/f",
        &[("alice", 45, &line2("A2"))],
    );
    merge(&repo, 44, "own");
    let (report, text) = estimate(&repo, "30");
    let e = &report["estimate"];
    assert_eq!((n(e, "conflicts"), n(e, "conflicts_same_author")), (0, 1));
    assert!(
        text.contains("1 conflicted with the same author on both sides (counted, no time claimed)"),
        "{text}"
    );
}

#[test]
fn estimate_gives_no_time_to_a_conflict_with_a_bot_only_side() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    land(&repo, "alice", 300, "src/f", LINES);
    git(&repo, &["tag", "start"]);
    land(&repo, "alice", 50, "src/f", &line2("A"));
    // Every commit on the merged side is a bot's: no person is on that side.
    branch(
        &repo,
        "deps",
        "start",
        "src/f",
        &[("renovate[bot]", 45, &line2("R"))],
    );
    merge(&repo, 44, "deps");
    let (report, text) = estimate(&repo, "30");
    let e = &report["estimate"];
    assert_eq!(
        (
            n(e, "conflicts"),
            n(e, "conflicts_high_volume"),
            n(e, "minutes")
        ),
        (0, 1, 0)
    );
    assert!(text.contains("Modeled    None found."), "{text}");
}

#[test]
fn history_leaves_out_bots_and_lockfiles_and_counts_reverts() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    land(&repo, "alice", 50, "src/f", "1\n");
    land(&repo, "dependabot[bot]", 45, "src/f", "2\n");
    land(&repo, "alice", 40, "Cargo.lock", "1\n");
    land(&repo, "bob", 35, "Cargo.lock", "2\n");
    git_as(&repo, "bob", 30, &["revert", "--no-edit", "HEAD"]);
    let report = history(&repo, "30");
    assert_eq!(totals(&report), (4, 2, 0, 0));
    assert_eq!(report["bot_commits_excluded"], 1);
    assert_eq!(report["noise_paths_excluded"], 3);
    assert_eq!(report["reverts"], 1);
    assert!(
        history_text(&repo, "30")
            .contains("Left out 1 bot commits and 3 lockfile or changelog changes.")
    );
}

#[test]
fn estimate_keeps_high_volume_conflicts_out_of_the_headline() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    // Over a one-day window two commits are 60 a month: alice counts as high volume.
    land(&repo, "alice", 5, "src/f", LINES);
    git(&repo, &["tag", "start"]);
    land(&repo, "alice", 3, "src/f", &line2("A"));
    branch(&repo, "bob", "start", "src/f", &[("bob", 2, &line2("B"))]);
    merge(&repo, 1, "bob");
    let (report, text) = estimate(&repo, "1");
    let e = &report["estimate"];
    assert_eq!(report["high_volume_authors"], 1);
    assert_eq!(
        (
            n(e, "conflicts"),
            n(e, "conflicts_high_volume"),
            n(e, "minutes")
        ),
        (0, 1, 0)
    );
    assert!(text.contains("1 conflicted with no person found on one side (bots only, or a renamed file) or an account landing over 50 commits a month (counted, no time claimed)"), "{text}");
    assert!(text.contains("Modeled    None found."), "{text}");
}

#[test]
fn history_rejects_zero_days_branch_scan_flags_and_a_bad_base() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    land(&repo, "alice", 1, "a", "1\n");
    for args in [
        &["--history", "0"][..],
        &["--history", "soon"],
        &["--history", "7", "--worktrees"],
        &["--history", "7", "--refs", "main"],
        &["--history", "7", "--include-merged"],
        &["--history", "7", "--merge-order"],
        &["--estimate"],
    ] {
        let out = run(&repo, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
    let out = run(
        &repo,
        &["--history", "7", "--text", "--base", "no-such-ref"],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(
        err.contains("no-such-ref does not resolve to a commit") && err.trim().lines().count() == 1,
        "{err}"
    );
}

/// Every file under `dir` with its length and modification time.
fn files_under(dir: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(next).unwrap() {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                pending.push(entry.path());
            } else {
                found.push((entry.path(), meta.len(), meta.modified().unwrap()));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn history_writes_nothing_to_the_repository() {
    let dir = TempDir::new().unwrap();
    let repo = history_repo(dir.path());
    land(&repo, "alice", 2, "a", "1\n");
    land(&repo, "bob", 1, "a", "2\n");
    let before = files_under(&repo);
    assert_eq!(totals(&history(&repo, "7")), (2, 2, 1, 1));
    assert_eq!(files_under(&repo), before);
}

mod worktree_observation {
    use std::time::{Duration, Instant};

    use agentscm::git_collisions::{
        Observed, WORKTREE_ENTRIES, WorktreeState, changed_during, worktree_state,
    };
    use agentscm::hub::hook::OBSERVED_PATHS;

    use super::*;

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    fn state(repo: &Path) -> WorktreeState {
        worktree_state(&git_path(), repo, soon(), None).unwrap()
    }

    #[test]
    fn a_nested_repository_and_a_linked_worktree_do_not_break_the_snapshot() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n")]);
        let nested = repo.join("nested");
        fs::create_dir(&nested).unwrap();
        git(&nested, &["init", "-q", "-b", "main"]);
        fs::write(nested.join("f"), "x\n").unwrap();
        git(&repo, &["worktree", "add", "-q", "-b", "side", "inner/wt"]);
        let before = state(&repo);
        assert!(before.valid());
        assert!(before.entries.contains_key("nested/"), "{before:?}");
        assert!(before.entries.contains_key("inner/wt/"), "{before:?}");
        assert!(before.entries["nested/"].size.is_some());
        fs::write(repo.join("a"), "changed\n").unwrap();
        let observed = between(&repo, &before, &state(&repo));
        assert_eq!(paths(&observed), ["a"]);
        // Removing the nested directory is reported by its plain path.
        fs::remove_dir_all(&nested).unwrap();
        let gone = between(&repo, &before, &state(&repo));
        assert!(paths(&gone).contains(&"nested"), "{gone:?}");
    }

    #[test]
    fn a_globally_ignored_file_is_hidden_when_the_excludes_file_is_given() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n")]);
        let excludes = dir.path().join("global-ignore");
        fs::write(&excludes, ".envrc\n").unwrap();
        fs::write(repo.join(".envrc"), "x\n").unwrap();
        fs::write(repo.join("kept"), "x\n").unwrap();
        let with = worktree_state(&git_path(), &repo, soon(), Some(&excludes)).unwrap();
        assert!(!with.entries.contains_key(".envrc") && with.entries.contains_key("kept"));
        assert!(state(&repo).entries.contains_key(".envrc"));
    }

    fn between(repo: &Path, before: &WorktreeState, after: &WorktreeState) -> Observed {
        changed_during(&git_path(), repo, before, after, 0, soon()).unwrap()
    }

    /// Commits dated before `since` are not this call's writes.
    fn between_since(
        repo: &Path,
        before: &WorktreeState,
        after: &WorktreeState,
        since: u64,
    ) -> Observed {
        changed_during(&git_path(), repo, before, after, since, soon()).unwrap()
    }

    fn git_old(repo: &Path, args: &[&str]) {
        let out = Command::new(git_path())
            .current_dir(repo)
            .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
            .env("GIT_AUTHOR_DATE", "2020-01-01T00:00:00Z")
            .args(NO_MAINTENANCE)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    }

    fn paths(observed: &Observed) -> Vec<&str> {
        observed.paths.iter().map(String::as_str).collect()
    }

    fn repo_with(dir: &Path, files: &[(&str, &str)]) -> PathBuf {
        let repo = dir.join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        for (name, text) in files {
            fs::write(repo.join(name), text).unwrap();
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "base"]);
        repo
    }

    #[test]
    fn no_change_reports_nothing() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n")]);
        let before = state(&repo);
        assert!(before.head.is_some() && before.entries.is_empty());
        let observed = between(&repo, &before, &state(&repo));
        assert_eq!(observed, Observed::default());
    }

    #[test]
    fn untracked_modified_and_deleted_paths_are_reported() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n"), ("b", "2\n"), ("c", "3\n")]);
        let before = state(&repo);
        fs::write(repo.join("new"), "n\n").unwrap();
        fs::write(repo.join("a"), "changed\n").unwrap();
        fs::remove_file(repo.join("b")).unwrap();
        let after = state(&repo);
        assert!(before.valid() && after.valid());
        assert_eq!(after.entries["new"].status, "??");
        assert_eq!(after.entries["b"].size, None);
        let observed = between(&repo, &before, &after);
        assert_eq!(paths(&observed), ["a", "b", "new"]);
        assert!(!observed.truncated);
    }

    #[test]
    fn a_second_edit_of_an_already_dirty_file_is_reported() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n"), ("other", "x\n")]);
        fs::write(repo.join("a"), "first\n").unwrap();
        fs::write(repo.join("other"), "y\n").unwrap();
        let before = state(&repo);
        // A different size, so the result does not depend on timestamp resolution.
        fs::write(repo.join("a"), "second, longer\n").unwrap();
        let observed = between(&repo, &before, &state(&repo));
        assert_eq!(paths(&observed), ["a"]);
    }

    #[test]
    fn works_from_a_subdirectory_of_the_checkout() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n")]);
        fs::create_dir(repo.join("sub")).unwrap();
        let sub = repo.join("sub");
        let before = state(&sub);
        fs::write(repo.join("sub/x"), "x\n").unwrap();
        fs::write(repo.join("a"), "changed\n").unwrap();
        let after = state(&sub);
        assert!(after.entries["a"].size.is_some());
        assert_eq!(paths(&between(&sub, &before, &after)), ["a", "sub/x"]);
    }

    #[test]
    fn a_commit_between_snapshots_is_reported_though_the_tree_is_clean() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n"), ("b", "2\n")]);
        let before = state(&repo);
        fs::write(repo.join("a"), "changed\n").unwrap();
        fs::write(repo.join("new"), "n\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "work"]);
        let after = state(&repo);
        assert!(after.entries.is_empty());
        assert_ne!(before.head, after.head);
        assert_eq!(paths(&between(&repo, &before, &after)), ["a", "new"]);
    }

    #[test]
    fn a_branch_switch_or_fast_forward_reports_no_commit_paths_but_a_carried_dirty_file_shows() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n"), ("b", "2\n")]);
        git(&repo, &["checkout", "-q", "-b", "side"]);
        fs::write(repo.join("brought"), "x\n").unwrap();
        fs::write(repo.join("a"), "side\n").unwrap();
        git(&repo, &["add", "."]);
        git_old(&repo, &["commit", "-qm", "side"]);
        git(&repo, &["checkout", "-q", "main"]);
        let since = 1_700_000_000;
        let before = state(&repo);
        git(&repo, &["checkout", "-q", "side"]);
        let after = state(&repo);
        assert_ne!(before.head, after.head);
        assert!(
            between_since(&repo, &before, &after, since)
                .paths
                .is_empty()
        );
        // The same movement as a fast-forward merge.
        git(&repo, &["checkout", "-q", "main"]);
        let before = state(&repo);
        git(&repo, &["merge", "-q", "--ff-only", "side"]);
        let after = state(&repo);
        assert!(
            between_since(&repo, &before, &after, since)
                .paths
                .is_empty()
        );
        // An uncommitted file the call leaves behind is still reported.
        let before = state(&repo);
        git(&repo, &["checkout", "-q", "--detach", "HEAD~1"]);
        fs::write(repo.join("scratch"), "s\n").unwrap();
        let after = state(&repo);
        assert_eq!(
            paths(&between_since(&repo, &before, &after, since)),
            ["scratch"]
        );
    }

    #[test]
    fn a_merge_commit_is_skipped_but_a_commit_made_in_the_call_is_reported() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n")]);
        git(&repo, &["checkout", "-q", "-b", "side"]);
        fs::write(repo.join("theirs"), "t\n").unwrap();
        git(&repo, &["add", "."]);
        git_old(&repo, &["commit", "-qm", "side"]);
        git(&repo, &["checkout", "-q", "main"]);
        fs::write(repo.join("ours"), "o\n").unwrap();
        git(&repo, &["add", "."]);
        git_old(&repo, &["commit", "-qm", "main"]);
        let since = 1_700_000_000;
        let before = state(&repo);
        git(&repo, &["merge", "-q", "--no-ff", "-m", "merge", "side"]);
        let after = state(&repo);
        assert_ne!(before.head, after.head);
        assert!(
            between_since(&repo, &before, &after, since)
                .paths
                .is_empty()
        );
        // A real commit after the snapshot time is reported, whatever else the call did.
        let before = state(&repo);
        fs::write(repo.join("mine"), "m\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "mine"]);
        let after = state(&repo);
        assert_eq!(
            paths(&between_since(&repo, &before, &after, since)),
            ["mine"]
        );
        // And once the snapshot time is after that commit, it no longer is.
        assert!(
            between_since(&repo, &before, &after, u64::MAX / 2)
                .paths
                .is_empty()
        );
    }

    #[test]
    fn repo_local_log_and_diff_settings_do_not_change_what_is_reported() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n")]);
        fs::create_dir(repo.join("sub")).unwrap();
        for (key, value) in [
            ("diff.relative", "true"),
            ("log.showRoot", "false"),
            ("log.showSignature", "true"),
            ("gpg.program", "/nonexistent/gpg"),
        ] {
            git(&repo, &["config", key, value]);
        }
        let before = state(&repo.join("sub"));
        fs::write(repo.join("outside"), "o\n").unwrap();
        fs::write(repo.join("sub/inside"), "i\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "work"]);
        let after = state(&repo.join("sub"));
        let observed = between_since(&repo.join("sub"), &before, &after, 1_700_000_000);
        assert_eq!(paths(&observed), ["outside", "sub/inside"]);
        // The first commit on an unborn branch, with `log.showRoot=false`.
        let fresh = dir.path().join("fresh");
        fs::create_dir(&fresh).unwrap();
        git(&fresh, &["init", "-q", "-b", "main"]);
        git(&fresh, &["config", "log.showRoot", "false"]);
        let before = state(&fresh);
        fs::write(fresh.join("f"), "f\n").unwrap();
        git(&fresh, &["add", "."]);
        git(&fresh, &["commit", "-qm", "first"]);
        let after = state(&fresh);
        assert_eq!(
            paths(&between_since(&fresh, &before, &after, 1_700_000_000)),
            ["f"]
        );
    }

    #[test]
    fn the_first_commit_on_an_unborn_branch_is_reported() {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let before = state(&repo);
        assert_eq!(before.head, None);
        fs::create_dir(repo.join("d")).unwrap();
        fs::write(repo.join("d/a"), "1\n").unwrap();
        fs::write(repo.join("b"), "2\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "first"]);
        let after = state(&repo);
        assert!(after.head.is_some());
        assert_eq!(paths(&between(&repo, &before, &after)), ["b", "d/a"]);
    }

    #[test]
    fn git_internals_are_never_reported() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n")]);
        let before = state(&repo);
        fs::write(repo.join(".git/scratch"), "x\n").unwrap();
        git(&repo, &["branch", "side"]);
        let after = state(&repo);
        assert!(after.entries.keys().all(|p| !p.starts_with(".git")));
        assert_eq!(between(&repo, &before, &after), Observed::default());
        // Even a snapshot that names one is not trusted.
        let mut bad = after.clone();
        bad.entries.insert(
            ".git/config".into(),
            after.entries.values().next().cloned().unwrap_or(
                agentscm::git_collisions::WorktreeEntry {
                    status: "??".into(),
                    size: Some(1),
                    mtime_ns: Some(1),
                },
            ),
        );
        assert!(!bad.valid());
        assert!(changed_during(&git_path(), &repo, &after, &bad, 0, soon()).is_err());
    }

    #[test]
    fn reported_paths_are_capped_and_marked_truncated() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n")]);
        let before = state(&repo);
        for i in 0..OBSERVED_PATHS + 5 {
            fs::write(repo.join(format!("f{i:04}")), "x\n").unwrap();
        }
        let observed = between(&repo, &before, &state(&repo));
        assert!(observed.truncated);
        assert_eq!(observed.paths.len(), OBSERVED_PATHS);
        assert_eq!(observed.paths[0], "f0000");
    }

    #[test]
    fn too_many_entries_is_an_error_not_a_short_list() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n")]);
        for i in 0..WORKTREE_ENTRIES + 1 {
            fs::write(repo.join(format!("f{i:05}")), "").unwrap();
        }
        assert!(worktree_state(&git_path(), &repo, soon(), None).is_err());
    }

    #[test]
    fn a_name_with_a_control_character_is_an_error() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n")]);
        fs::write(repo.join("odd\u{1}name"), "").unwrap();
        assert!(worktree_state(&git_path(), &repo, soon(), None).is_err());
    }

    #[test]
    fn git_failure_and_a_passed_deadline_are_errors() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n")]);
        let past = Instant::now() - Duration::from_secs(1);
        assert!(worktree_state(&git_path(), &repo, past, None).is_err());
        let snapshot = state(&repo);
        assert!(changed_during(&git_path(), &repo, &snapshot, &snapshot, 0, past).is_err());
        // A moved HEAD needs Git, which is not run after the deadline.
        fs::write(repo.join("a"), "2\n").unwrap();
        git(&repo, &["commit", "-qam", "next"]);
        assert!(changed_during(&git_path(), &repo, &snapshot, &state(&repo), 0, past).is_err());
        // Not a repository.
        let plain = dir.path().join("plain");
        fs::create_dir(&plain).unwrap();
        assert!(worktree_state(&git_path(), &plain, soon(), None).is_err());
    }

    #[test]
    fn decoding_is_strict() {
        let dir = TempDir::new().unwrap();
        let repo = repo_with(dir.path(), &[("a", "1\n")]);
        fs::write(repo.join("n"), "x\n").unwrap();
        let snapshot = state(&repo);
        let value = serde_json::to_value(&snapshot).unwrap();
        let back: WorktreeState = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(back, snapshot);
        assert!(back.valid());

        let mut extra = value.clone();
        extra["extra"] = json!(1);
        assert!(serde_json::from_value::<WorktreeState>(extra).is_err());
        let mut extra = value.clone();
        extra["entries"]["n"]["extra"] = json!(1);
        assert!(serde_json::from_value::<WorktreeState>(extra).is_err());

        for head in [
            json!("nothex"),
            json!("abcd"),
            json!(format!("{:0>40}", "g")),
        ] {
            let mut bad = value.clone();
            bad["head"] = head;
            let decoded: WorktreeState = serde_json::from_value(bad).unwrap();
            assert!(!decoded.valid());
        }
        let mut unborn = value.clone();
        unborn["head"] = Value::Null;
        assert!(
            serde_json::from_value::<WorktreeState>(unborn)
                .unwrap()
                .valid()
        );
        let mut odd = value;
        odd["entries"]["../x"] = odd["entries"]["n"].clone();
        assert!(
            !serde_json::from_value::<WorktreeState>(odd)
                .unwrap()
                .valid()
        );
    }
}

fn head(dir: &Path) -> String {
    let out = Command::new(git_path())
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A waiter's checkout is told apart four ways: the holder's commit is not there, is there but
/// not in `HEAD`, is in `HEAD`, or Git cannot say.
#[test]
fn pickup_tells_a_missing_commit_from_an_unmerged_one() {
    use agentscm::git_collisions::pickup;
    use agentscm::hub::coordination::PickupState;
    use std::time::{Duration, Instant};
    let tmp = TempDir::new().unwrap();
    let (holder, waiter) = (tmp.path().join("holder"), tmp.path().join("waiter"));
    fs::create_dir(&holder).unwrap();
    git(&holder, &["init", "-q", "-b", "main"]);
    fs::write(holder.join("cart.py"), "base\n").unwrap();
    git(&holder, &["add", "-A"]);
    git(&holder, &["commit", "-qm", "base"]);
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            holder.to_str().unwrap(),
            waiter.to_str().unwrap(),
        ],
    );
    commit_file(&holder, "holder", "cart.py", "discount\n");
    let revision = head(&holder);
    let until = || Instant::now() + Duration::from_secs(5);
    let check = |dir: &Path, rev: &str| pickup(&git_path(), dir, rev, until());
    assert_eq!(check(&waiter, &revision), PickupState::MissingObject);
    git(&waiter, &["fetch", "-q", "origin", "main"]);
    assert_eq!(check(&waiter, &revision), PickupState::NotIncorporated);
    git(&waiter, &["merge", "-q", "--no-edit", &revision]);
    assert_eq!(check(&waiter, &revision), PickupState::Observed);
    // Not a repository, and not a commit id: Git cannot say.
    assert_eq!(check(tmp.path(), &revision), PickupState::Unavailable);
    assert_eq!(check(&waiter, "main"), PickupState::Unavailable);
}

fn peer_in<'a>(
    snapshot: &'a agentscm::git_collisions::AdvisorySnapshot,
    name: &str,
) -> &'a agentscm::git_collisions::AdvisoryPeer {
    snapshot
        .peers
        .iter()
        .find(|peer| peer.name == name)
        .unwrap_or_else(|| panic!("{name}: {:?}", snapshot.peers))
}

/// #768 replay: a real conflict gets a landing order, a same-file change without conflict gets
/// none, and a checkout that sees neither branch gets no line at all.
#[test]
fn branch_advisory_orders_only_a_proven_conflict() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let lines = |at: usize, text: &str| {
        (1..=12)
            .map(|n| {
                if n == at {
                    format!("{text}\n")
                } else {
                    format!("{n}\n")
                }
            })
            .collect::<String>()
    };
    fs::write(repo.join("h"), lines(0, "")).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    // Nothing beyond the base: no peers, no order.
    let alone = advisory(&repo);
    assert!(alone.peers.is_empty() && alone.landing_lines().is_empty());

    git(
        &repo,
        &["remote", "add", "origin", "https://example.invalid/r.git"],
    );
    for (branch, at, text, date) in [
        ("feat-early", 2, "EARLY", "@1700000000"),
        ("feat-same", 11, "SAME", "@1700000100"),
        ("mine", 2, "MINE", "@1700086400"),
    ] {
        git(&repo, &["checkout", "-q", "-b", branch, "main"]);
        fs::write(repo.join("h"), lines(at, text)).unwrap();
        git(&repo, &["commit", "-qam", branch, "--date", date]);
        if branch == "feat-early" {
            // Its pushed copy is one commit behind: the same branch, seen twice.
            git(
                &repo,
                &["update-ref", "refs/remotes/origin/feat-early", "HEAD"],
            );
            fs::write(repo.join("h"), lines(at, "EARLY 2")).unwrap();
            git(&repo, &["commit", "-qam", "more", "--date", date]);
        }
    }
    // Another agent works on feat-early in a linked worktree with uncommitted edits.
    let early = dir.path().join("early");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            early.to_str().unwrap(),
            "feat-early",
        ],
    );
    fs::write(early.join("h"), lines(2, "EARLY DIRTY")).unwrap();
    let snapshot = advisory(&repo);
    let peer = |name: &str| peer_in(&snapshot, name);
    // The dirty worktree stays first, and the proof stays with the branch, not the worktree.
    assert_eq!(snapshot.peers[0].kind, "worktree", "{:?}", snapshot.peers);
    assert!(!snapshot.peers[0].conflict);
    // One conflict line per branch, though both copies conflict.
    assert!(peer("feat-early").conflict != peer("origin/feat-early").conflict);
    let peer = |name: &str| {
        let local = peer_in(&snapshot, name);
        if local.conflict {
            local
        } else {
            peer_in(&snapshot, &format!("origin/{name}"))
        }
    };
    assert!(peer("feat-early").conflict);
    assert_eq!(peer("feat-early").started, Some(1_700_000_000));
    assert!(
        !peer_in(&snapshot, "feat-same").conflict,
        "same file, clean merge"
    );
    assert_eq!(snapshot.head_started, Some(1_700_086_400));
    let order = snapshot.landing_lines();
    assert_eq!(order.len(), 1, "{order:?}");
    assert!(
        order[0].contains("Git reports a merge conflict between this checkout's HEAD")
            && order[0].contains("feat-early should land first (it started first); rebase or merge the base after it lands")
            && !order[0].contains("feat-same"),
        "{}",
        order[0]
    );
    // The snapshot round-trips through the hook's cache with its verdicts.
    let cached: agentscm::git_collisions::AdvisorySnapshot =
        serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
    assert_eq!(cached.landing_lines(), order);

    // This checkout's own pushed copy, rewritten locally, is the same work and not a peer.
    git(
        &repo,
        &["update-ref", "refs/remotes/origin/mine", &snapshot.head],
    );
    fs::write(repo.join("h"), lines(2, "MINE AGAIN")).unwrap();
    git(
        &repo,
        &[
            "commit",
            "-q",
            "--amend",
            "-am",
            "mine",
            "--date",
            "@1700086400",
        ],
    );
    let rewritten = advisory(&repo);
    assert!(!peer_in(&rewritten, "origin/mine").conflict);
    assert_eq!(rewritten.landing_lines().len(), 1);

    // A peer that already landed by squash is not waiting to land: follow-up work on the new
    // base conflicts with it, but not with the base.
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["merge", "-q", "--squash", "feat-early"]);
    git(&repo, &["commit", "-qm", "squash feat-early"]);
    git(&repo, &["checkout", "-q", "-b", "follow", "main"]);
    fs::write(repo.join("h"), lines(2, "FOLLOW")).unwrap();
    git(&repo, &["commit", "-qam", "follow"]);
    let landed = advisory(&repo);
    // `mine` conflicts with the new base itself, so the pair proves nothing either.
    assert!(
        landed.landing_lines().is_empty(),
        "{:?}",
        landed.landing_lines()
    );

    // A HEAD that conflicts with the base gets no order against a fresh peer.
    git(&repo, &["checkout", "-q", "-b", "fresh", "main"]);
    fs::write(repo.join("h"), lines(2, "FRESH")).unwrap();
    git(&repo, &["commit", "-qam", "fresh"]);
    git(&repo, &["checkout", "-q", "mine"]);
    let stale = advisory(&repo);
    let said = stale.landing_lines();
    assert!(stale.head_conflicts_with_base && stale.peers.iter().all(|p| !p.conflict));
    assert!(
        said.len() == 1 && said[0].contains("conflicts with the base main"),
        "{said:?}"
    );

    // Back on the base, this checkout has no commits of its own: nothing is proven.
    git(&repo, &["checkout", "-q", "main"]);
    let base = advisory(&repo);
    assert!(base.peers.iter().all(|peer| !peer.conflict) && base.landing_lines().is_empty());
}
