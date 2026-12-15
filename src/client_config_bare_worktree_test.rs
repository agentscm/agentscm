use std::path::Path;
use std::process::Command;

use super::{Connection, connection_for_checkout, main_checkout};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn bare_repo_worktrees_inherit_connection_from_bare_dir_or_sibling_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let seed = tmp.path().join("seed");
    std::fs::create_dir(&seed).unwrap();
    git(&seed, &["init", "--quiet"]);
    git(&seed, &["config", "user.name", "Test"]);
    git(&seed, &["config", "user.email", "test@example.com"]);
    std::fs::write(seed.join("README.md"), "hi\n").unwrap();
    git(&seed, &["add", "README.md"]);
    git(&seed, &["commit", "--quiet", "-m", "init"]);

    let bare = tmp.path().join("project.git");
    git(
        tmp.path(),
        &[
            "clone",
            "--bare",
            "--quiet",
            seed.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    let bare = bare.canonicalize().unwrap();

    let wt_a = tmp.path().join("wt-a");
    let wt_b = tmp.path().join("wt-b");
    git(
        &bare,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "branch-a",
            wt_a.to_str().unwrap(),
        ],
    );
    git(
        &bare,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "branch-b",
            wt_b.to_str().unwrap(),
        ],
    );
    let wt_a = wt_a.canonicalize().unwrap();
    let wt_b = wt_b.canonicalize().unwrap();

    assert_eq!(main_checkout(&wt_a), wt_a);
    assert_eq!(main_checkout(&wt_b), wt_b);

    // Point the bare repo's origin at a recognizable GitHub URL so is_current_in validates.
    git(
        &bare,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/project.git",
        ],
    );

    let make_conn = |root: std::path::PathBuf| Connection {
        root,
        origin_host: "github.com".into(),
        hub: "https://hub.example".into(),
        repo: "acme/project".into(),
        token_file: tmp.path().join("token"),
        report_completion: false,
        owned_token_id: None,
        owned_token_expires_at: None,
        agents: Vec::new(),
    };

    // Connection registered on one bare-repo worktree is inherited by sibling worktrees
    // and passes is_current_in for the inherited worktree.
    let on_wt_a = vec![make_conn(wt_a.clone())];
    let (inherited, resolved_root) =
        connection_for_checkout(&on_wt_a, &wt_b.join("README.md")).unwrap();
    assert_eq!(inherited.root, wt_a);
    assert_eq!(resolved_root, wt_b);
    assert!(super::is_current_in(inherited, &resolved_root));

    // An unrelated repository never inherits the bare repo's connection.
    assert_eq!(connection_for_checkout(&on_wt_a, &seed), None);
}
