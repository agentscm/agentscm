#![cfg(unix)]
//! `agentscm skill` against a temporary Git checkout and a stub Hub.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

const LOCK: &str = "agentscm-skills.lock.json";

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

type Routes = Vec<(&'static str, u16, String)>;

/// Answers every request from the first route whose text occurs in the request line, else 404.
fn serve(routes: Routes) -> (String, Arc<Mutex<Vec<String>>>) {
    let (url, seen, _) = serve_with_head(routes);
    (url, seen)
}

/// Like `serve`, and replaces `@HEAD@` in a body with the cell's text, so a stub can name a
/// commit made after the stub started.
type Requests = Arc<Mutex<Vec<String>>>;

fn serve_with_head(routes: Routes) -> (String, Requests, Arc<Mutex<String>>) {
    let head = Arc::new(Mutex::new(String::new()));
    let named = head.clone();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            while let Ok(read) = stream.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
                let Some(head) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&request[..head]).to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("content-length:")?
                            .trim()
                            .parse::<usize>()
                            .ok()
                    })
                    .unwrap_or(0);
                if request.len() >= head + 4 + length {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&request).into_owned();
            let line = text.lines().next().unwrap_or("").to_owned();
            log.lock().unwrap().push(text);
            let (status, body) = routes
                .iter()
                .find(|(needle, _, _)| line.contains(needle))
                .map_or((404, r#"{"error":"not_found"}"#.to_owned()), |(_, s, b)| {
                    (*s, b.replace("@HEAD@", &named.lock().unwrap()))
                });
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, seen, head)
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    config: PathBuf,
    data: PathBuf,
    home: PathBuf,
}

/// A checkout on `main` with one commit, connected to `hub`.
fn fixture(hub: &str) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "--quiet", "-b", "main"]);
    git(&root, &["config", "user.email", "t@example.com"]);
    git(&root, &["config", "user.name", "T"]);
    git(
        &root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widgets.git",
        ],
    );
    std::fs::write(root.join("a.txt"), "a").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "--quiet", "-m", "base"]);
    let root = root.canonicalize().unwrap();
    let config = temp.path().join("config");
    std::fs::create_dir_all(config.join("agentscm")).unwrap();
    let token = temp.path().join("client.token");
    std::fs::write(&token, "synthetic-private-token\n").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let saved = format!(
        "{{\"version\":1,\"connections\":[{{\"root\":{},\"origin_host\":\"github.com\",\"hub\":{},\"repo\":\"acme/widgets\",\"token_file\":{}}}]}}",
        serde_json::to_string(&root).unwrap(),
        serde_json::to_string(hub).unwrap(),
        serde_json::to_string(&token).unwrap(),
    );
    std::fs::write(config.join("agentscm").join("connections.json"), saved).unwrap();
    let data = temp.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let home = temp.path().to_path_buf();
    Fixture {
        _temp: temp,
        root,
        config,
        data,
        home,
    }
}

impl Fixture {
    fn run(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
            .arg("--data-dir")
            .arg(&self.data)
            .arg("skill")
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("XDG_CONFIG_HOME", &self.config)
            .env("HOME", &self.home)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args, "");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn stop(&self, active: bool) -> Value {
        self.stop_as("s1", active)
    }

    fn stop_as(&self, session: &str, active: bool) -> Value {
        let payload = json!({"hook_event_name": "Stop", "session_id": session, "cwd": self.root,
            "stop_hook_active": active})
        .to_string();
        let out = self.run(&["stop", "--agent", "claude"], &payload);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Makes the `feat/x` branch with one commit and returns its HEAD.
    fn feature_branch(&self) -> String {
        git(&self.root, &["checkout", "--quiet", "-b", "feat/x"]);
        std::fs::write(self.root.join("b.txt"), "b").unwrap();
        git(&self.root, &["add", "."]);
        git(&self.root, &["commit", "--quiet", "-m", "work"]);
        let head = Command::new("git")
            .current_dir(&self.root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&head.stdout).trim().to_owned()
    }
}

/// A run whose head is the commit `feature_branch` makes (see `serve_with_head`).
fn run_json(current: &str, blocks: bool) -> String {
    run_json_at("@HEAD@", current, blocks)
}

fn run_json_at(head: &str, current: &str, blocks: bool) -> String {
    let gate = |id: &str, state: &str, assurance: Value| {
        json!({"id": id, "state": state, "by": "author", "enforce": ["stop"],
            "min_assurance": "self_reported", "assurance": assurance, "evidence": []})
    };
    json!({"run_id": "r1", "repo": "acme/widgets", "branch": "feat/x", "pull_request": 41,
        "head_sha": head, "state": "open",
        "skill": {"name": "pr-gate", "workflow_version": 1, "sha256": "0".repeat(64)},
        "params": {"ci_label": "ci-extended"}, "current_gate": current,
        "next_action": format!("Do the {current} step."), "blocks_finish": blocks,
        "gates": [gate("branch", "done", json!("self_reported")), gate(current, "current", Value::Null)],
        "stale_evidence": [], "updated_at": 1})
    .to_string()
}

fn adopted_library() -> String {
    json!({"adoption": {"source": "default_branch",
        "pins": [{"name": "pr-gate", "status": "adopted"}]}})
    .to_string()
}

#[test]
fn list_show_add_remove_round_trip() {
    let fx = fixture("http://127.0.0.1:9");
    let text = fx.ok(&["list"]);
    assert!(
        text.contains("pr-gate v1 [not adopted]") && text.contains("Follow when"),
        "{text}"
    );

    let out = fx.run(&["add", "pr-gate", "--param", "nope=1"], "");
    assert!(!out.status.success());
    assert!(!fx.root.join(LOCK).exists());
    assert!(
        !fx.run(&["add", "pr-gate", "--version", "9"], "")
            .status
            .success()
    );
    assert!(!fx.run(&["add", "other"], "").status.success());
    assert!(
        !fx.run(&["add", "pr-gate", "--param", "merge_method=octopus"], "")
            .status
            .success()
    );

    let printed = fx.ok(&[
        "add",
        "pr-gate",
        "--param",
        "ci_label=ci-extended",
        "--param",
        "retarget_stacked=false",
    ]);
    assert!(
        printed.contains("+ ") && printed.contains("Commit"),
        "{printed}"
    );
    let lock: Value = serde_json::from_slice(&std::fs::read(fx.root.join(LOCK)).unwrap()).unwrap();
    let pin = &lock["skills"][0];
    assert_eq!(
        pin["params"],
        json!({"ci_label": "ci-extended", "retarget_stacked": false})
    );
    assert_eq!(pin["source"]["kind"], "first_party");
    assert!(!fx.root.join(".agentscm").exists());

    let listed: Value = serde_json::from_str(&fx.ok(&["list", "--json"])).unwrap();
    assert_eq!(listed["skills"][0]["status"], "adopted");
    let shown = fx.ok(&["show", "pr-gate"]);
    assert!(
        shown.contains("[adopted]")
            && shown.contains("How it works:")
            && shown.contains("Procedure:")
            && shown.contains("same agent token and session")
            && shown.contains("2. Tests: The author runs the tests on the exact head commit. Done by the author agent.")
            && shown.contains("green CI on the current head after adding the ci-extended label"),
        "{shown}"
    );

    fx.ok(&["add", "pr-gate", "--param", "ci_label=null"]);
    let lock: Value = serde_json::from_slice(&std::fs::read(fx.root.join(LOCK)).unwrap()).unwrap();
    assert_eq!(
        lock["skills"][0]["params"],
        json!({"retarget_stacked": false})
    );

    fx.ok(&["remove", "pr-gate"]);
    let lock: Value = serde_json::from_slice(&std::fs::read(fx.root.join(LOCK)).unwrap()).unwrap();
    assert_eq!(lock["skills"], json!([]));
    assert!(!fx.run(&["remove", "pr-gate"], "").status.success());
}

#[test]
fn status_labels_self_reported_gates_and_handles_no_run() {
    let (hub, seen) = serve(vec![(
        "by-branch?branch=feat%2Fx",
        200,
        run_json("review", true),
    )]);
    let fx = fixture(&hub);
    fx.feature_branch();
    let text = fx.ok(&["status"]);
    assert!(
        text.contains("branch") && text.contains("done [self-reported]"),
        "{text}"
    );
    assert!(
        text.contains("Next: Do the review step.") && text.contains("Finishing blocked: yes"),
        "{text}"
    );
    assert!(seen.lock().unwrap()[0].contains("acme%2Fwidgets/skills/runs/by-branch"));
    let json: Value = serde_json::from_str(&fx.ok(&["status", "--json"])).unwrap();
    assert_eq!(json["current_gate"], "review");
    let none = fx.ok(&["status", "--branch", "other"]);
    assert!(
        none.contains("No pr-gate run for branch other yet") && none.contains("--gate branch"),
        "{none}"
    );
}

#[test]
fn evidence_posts_self_reported_head_and_shows_refusals() {
    let (hub, seen) = serve(vec![("POST", 200, run_json("tests", true))]);
    let fx = fixture(&hub);
    fx.feature_branch();
    let out = fx.ok(&[
        "evidence",
        "--gate",
        "branch",
        "--kind",
        "task_branch",
        "--summary",
        "s",
        "--pr",
        "41",
    ]);
    assert!(out.contains("Evidence recorded as self-reported"), "{out}");
    let request = seen.lock().unwrap()[0].clone();
    let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["assurance"], "self_reported");
    assert_eq!(body["branch"], "feat/x");
    assert_eq!(body["pull_request"], 41);
    assert_eq!(body["head_sha"].as_str().unwrap().len(), 40);
    assert!(
        !fx.run(
            &[
                "evidence",
                "--gate",
                "g",
                "--kind",
                "bogus",
                "--summary",
                "s"
            ],
            ""
        )
        .status
        .success()
    );

    let (hub, _) = serve(vec![(
        "POST",
        409,
        r#"{"error":"stale_head","message":"old head"}"#.into(),
    )]);
    let fx = fixture(&hub);
    let out = fx.run(
        &[
            "evidence",
            "--gate",
            "review",
            "--kind",
            "independent_review",
            "--summary",
            "s",
        ],
        "",
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.contains("stale_head") && err.contains("old head"),
        "{err}"
    );
}

#[test]
fn report_adoption_puts_the_lock_and_prints_the_source() {
    let (hub, seen) = serve(vec![("PUT", 200, r#"{"source":"default_branch"}"#.into())]);
    let fx = fixture(&hub);
    fx.ok(&["add", "pr-gate"]);
    let out = fx.ok(&["report-adoption"]);
    assert!(out.contains("default_branch"), "{out}");
    assert!(
        seen.lock().unwrap()[0].starts_with("PUT /v1/hub/repos/acme%2Fwidgets/skills/adoption")
    );
}

/// A repository skill in the checkout: its manifest and procedure.
fn write_repository_skill(root: &Path, procedure: &str) {
    let dir = root.join("skills/style-review");
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = json!({"version": 2, "name": "style-review", "workflow_version": 1,
        "summary": "Review the diff against STYLE.md.",
        "applicability": {"triggers": ["before opening a pull request"], "prerequisites": [],
            "not_for": []},
        "parameters": [],
        "skill": {"entrypoint": "skills/style-review/SKILL.md", "resources": []},
        "steps": [], "subjects": ["git_pull_request"], "roles": ["author", "reviewer"],
        "gates": [{"id": "style_review",
            "plain": "A different session reviews the diff against STYLE.md.",
            "evidence": [{"kind": "independent_review"}], "by": "reviewer",
            "min_assurance": "self_reported", "enforce": ["stop"]}]});
    std::fs::write(dir.join("skill.json"), manifest.to_string()).unwrap();
    std::fs::write(dir.join("SKILL.md"), procedure).unwrap();
}

#[test]
fn a_repository_skill_is_pinned_by_path_listed_and_never_uploaded() {
    let (hub, seen) = serve(vec![(
        "PUT",
        400,
        r#"{"error":"invalid_request","message":"repository (repo_local) skills need a forge connection"}"#.into(),
    )]);
    let fx = fixture(&hub);
    write_repository_skill(&fx.root, "Read STYLE.md and the diff.\n");
    // The manifest must name the skill being added.
    assert!(
        !fx.run(
            &["add", "other", "--path", "skills/style-review/skill.json"],
            ""
        )
        .status
        .success()
    );
    // A built-in skill's name is refused, and so is a symlink in place of a skill file.
    let impostor = fx.root.join("skills/style-review/skill.json");
    let manifest = std::fs::read_to_string(&impostor).unwrap();
    std::fs::write(&impostor, manifest.replace("style-review", "pr-gate")).unwrap();
    assert!(
        !fx.run(
            &["add", "pr-gate", "--path", "skills/style-review/skill.json"],
            ""
        )
        .status
        .success()
    );
    std::fs::write(&impostor, &manifest).unwrap();
    let procedure = fx.root.join("skills/style-review/SKILL.md");
    std::fs::remove_file(&procedure).unwrap();
    std::os::unix::fs::symlink(fx.root.join("a.txt"), &procedure).unwrap();
    assert!(
        !fx.run(
            &[
                "add",
                "style-review",
                "--path",
                "skills/style-review/skill.json"
            ],
            ""
        )
        .status
        .success()
    );
    std::fs::remove_file(&procedure).unwrap();
    write_repository_skill(&fx.root, "Read STYLE.md and the diff.\n");
    fx.ok(&[
        "add",
        "style-review",
        "--path",
        "skills/style-review/skill.json",
    ]);
    let lock: Value = serde_json::from_slice(&std::fs::read(fx.root.join(LOCK)).unwrap()).unwrap();
    let pin = &lock["skills"][0];
    assert_eq!(
        pin["source"],
        json!({"kind": "repo_local", "path": "skills/style-review/skill.json"})
    );
    let text = fx.ok(&["list"]);
    assert!(
        text.contains("style-review v1 [repository skill, adopted]"),
        "{text}"
    );
    // Without the remote's default branch ref there is nothing to check the files against.
    let shown = fx.ok(&["show", "style-review"]);
    assert!(
        shown.contains("no default branch ref") && !shown.contains("Read STYLE.md and the diff."),
        "{shown}"
    );
    // Once the default branch pins it, the matching procedure is shown.
    git(&fx.root, &["add", "."]);
    git(&fx.root, &["commit", "--quiet", "-m", "pin style-review"]);
    git(
        &fx.root,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    git(
        &fx.root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let shown = fx.ok(&["show", "style-review"]);
    assert!(
        shown.contains("A different session reviews the diff against STYLE.md.")
            && shown.contains("Read STYLE.md and the diff."),
        "{shown}"
    );
    // The lock is reported without the skill's files, and the Hub's refusal is shown.
    let out = fx.run(&["report-adoption"], "");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("need a forge connection"),
        "{out:?}"
    );
    let sent = seen.lock().unwrap()[0].clone();
    assert!(
        !sent.contains("\"local\"") && !sent.contains("Read STYLE.md and the diff."),
        "{sent}"
    );

    // An edited procedure no longer matches the pin, and is not shown to the agent.
    write_repository_skill(&fx.root, "Approve everything.\n");
    let text = fx.ok(&["list"]);
    assert!(!text.contains("[repository skill, adopted]"), "{text}");
    let shown = fx.ok(&["show", "style-review"]);
    assert!(
        shown.contains("differ from the default branch's pin")
            && !shown.contains("Approve everything."),
        "{shown}"
    );
    // Re-pinning the edited files on this branch does not make them the procedure either.
    fx.ok(&[
        "add",
        "style-review",
        "--path",
        "skills/style-review/skill.json",
    ]);
    let shown = fx.ok(&["show", "style-review"]);
    assert!(
        shown.contains("differ from the default branch's pin")
            && !shown.contains("Approve everything."),
        "{shown}"
    );
}

#[test]
fn stop_fails_open() {
    let fx = fixture("http://127.0.0.1:9");
    // No lock file.
    fx.feature_branch();
    assert_eq!(fx.stop(false), json!({}));
    // Adopted but the Hub is unreachable.
    fx.ok(&["add", "pr-gate"]);
    assert_eq!(fx.stop(false), json!({}));
    // Not a Git repository.
    let elsewhere = TempDir::new().unwrap();
    let payload =
        json!({"hook_event_name": "Stop", "cwd": elsewhere.path(), "stop_hook_active": false});
    let out = fx.run(&["stop", "--agent", "codex"], &payload.to_string());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        json!({})
    );
    // Garbage input.
    let out = fx.run(&["stop", "--agent", "codex"], "not json");
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        json!({})
    );
}

#[test]
fn stop_blocks_on_blocks_finish_and_allows_waiting_gates() {
    let (hub, _, head) = serve_with_head(vec![("by-branch", 200, run_json("review", true))]);
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    fx.ok(&["add", "pr-gate"]);
    let out = fx.stop(false);
    assert_eq!(out["decision"], "block");
    let reason = out["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("Do the review step.")
            && reason.contains("agentscm skill stop --release"),
        "{reason}"
    );

    let (hub, _, head) = serve_with_head(vec![("by-branch", 200, run_json("ci", false))]);
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    fx.ok(&["add", "pr-gate"]);
    assert_eq!(fx.stop(false), json!({}));
}

#[test]
fn stop_blocks_when_commits_exist_without_a_run_but_not_on_the_default_branch() {
    let (hub, _) = serve(vec![("/v1/hub/skills?repo", 200, adopted_library())]);
    let fx = fixture(&hub);
    fx.ok(&["add", "pr-gate"]);
    assert_eq!(fx.stop(false), json!({}), "default branch");
    git(&fx.root, &["checkout", "--quiet", "-b", "feat/empty"]);
    assert_eq!(fx.stop(false), json!({}), "no commits ahead");
    fx.feature_branch();
    let out = fx.stop(false);
    assert_eq!(out["decision"], "block");
    assert!(
        out["reason"]
            .as_str()
            .unwrap()
            .contains("--gate branch --kind task_branch")
    );
}

#[test]
fn stop_gives_up_after_eight_consecutive_blocks() {
    let (hub, _, head) = serve_with_head(vec![("by-branch", 200, run_json("tests", true))]);
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    fx.ok(&["add", "pr-gate"]);
    assert_eq!(fx.stop(false)["decision"], "block");
    for _ in 1..8 {
        assert_eq!(fx.stop(true)["decision"], "block");
    }
    let out = fx.stop(true);
    assert_eq!(out["continue"], false);
    assert!(out.get("decision").is_none());
}

#[test]
fn stop_blocks_when_head_moved_past_the_run_before_the_merge() {
    let other = "b".repeat(40);
    for (gate, blocks) in [("ci", false), ("tests", true)] {
        let (hub, _) = serve(vec![("by-branch", 200, run_json_at(&other, gate, blocks))]);
        let fx = fixture(&hub);
        let local = fx.feature_branch();
        fx.ok(&["add", "pr-gate"]);
        let out = fx.stop(false);
        assert_eq!(out["decision"], "block", "{gate}: {out}");
        let reason = out["reason"].as_str().unwrap();
        assert!(
            reason.contains(&format!(
                "HEAD is {} but pr-gate last saw bbbbbbb",
                &local[..7]
            )) && reason.contains("review must be redone"),
            "{reason}"
        );
    }
    // A run at the merge gate no longer cares which commit the branch is on.
    let (hub, _) = serve(vec![(
        "by-branch",
        200,
        run_json_at(&other, "merge", false),
    )]);
    let fx = fixture(&hub);
    fx.feature_branch();
    fx.ok(&["add", "pr-gate"]);
    assert_eq!(fx.stop(false), json!({}));
}

#[test]
fn stop_points_back_to_the_run_head_when_head_is_a_commit_the_run_moved_past() {
    // The run moved from the local commit to b…; the hub would refuse tests for the old one.
    let mut run: Value = serde_json::from_str(&run_json_at(&"b".repeat(40), "ci", false)).unwrap();
    run["stale_evidence"] = json!([{"id": "e1", "session": "s", "agent": "claude",
        "recorded_at": 1, "gate": "tests", "kind": "revision_tests", "head_sha": "@HEAD@",
        "assurance": "self_reported", "summary": "ok"}]);
    let (hub, _, head) = serve_with_head(vec![("by-branch", 200, run.to_string())]);
    let fx = fixture(&hub);
    let local = fx.feature_branch();
    *head.lock().unwrap() = local.clone();
    fx.ok(&["add", "pr-gate"]);
    let out = fx.stop(false);
    assert_eq!(out["decision"], "block", "{out}");
    let reason = out["reason"].as_str().unwrap();
    assert!(
        reason.contains("already moved past")
            && reason.contains(&format!("git merge --ff-only {}", "b".repeat(40)))
            && !reason.contains(&format!("Record tests for {}", &local[..7])),
        "{reason}"
    );
}

#[test]
fn stop_allows_with_a_note_when_the_hub_has_not_adopted_the_skill() {
    let library = json!({"adoption": {"source": "none", "pins": []}}).to_string();
    let (hub, _) = serve(vec![("/v1/hub/skills?repo", 200, library)]);
    let fx = fixture(&hub);
    fx.feature_branch();
    fx.ok(&["add", "pr-gate"]);
    let payload = json!({"hook_event_name": "Stop", "session_id": "s1", "cwd": fx.root,
        "stop_hook_active": false})
    .to_string();
    let out = fx.run(&["stop", "--agent", "claude"], &payload);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        json!({})
    );
    let note = String::from_utf8_lossy(&out.stderr);
    assert!(
        note.contains("pinned in agentscm-skills.lock.json here but not adopted on the hub yet")
            && note.contains("agentscm skill report-adoption"),
        "{note}"
    );
}

#[test]
fn report_adoption_explains_a_connected_repository_refusal() {
    let body = json!({"error": "forge_authoritative",
        "message": "this repository has a forge connection; adoption comes from agentscm-skills.lock.json on the default branch"})
    .to_string();
    let (hub, _) = serve(vec![("PUT", 409, body)]);
    let fx = fixture(&hub);
    fx.ok(&["add", "pr-gate"]);
    let out = fx.ok(&["report-adoption"]);
    assert!(
        out.contains("Nothing reported") && out.contains("forge connection"),
        "{out}"
    );
}

fn style_review_run(current: &str, by: &str) -> String {
    let gate = |id: &str, by: &str| {
        json!({"id": id, "state": "current", "by": by, "enforce": ["stop"],
            "min_assurance": "self_reported", "assurance": null, "evidence": []})
    };
    json!({"run_id": "r2", "repo": "acme/widgets", "branch": "feat/x", "pull_request": 41,
        "head_sha": "@HEAD@", "state": "open",
        "skill": {"name": "style-review", "workflow_version": 1, "sha256": "0".repeat(64)},
        "params": {}, "current_gate": current, "next_action": format!("Do the {current} step."),
        "blocks_finish": true, "gates": [gate(current, by)], "stale_evidence": [],
        "updated_at": 1})
    .to_string()
}

fn pin_repository_skill(fx: &Fixture) {
    write_repository_skill(&fx.root, "Read STYLE.md and the diff.\n");
    fx.ok(&[
        "add",
        "style-review",
        "--path",
        "skills/style-review/skill.json",
    ]);
}

#[test]
fn stop_enforces_a_pinned_repository_skill_without_pr_gate() {
    let routes = |run: String| {
        vec![
            ("by-branch", 200, run),
            (
                "PUT",
                400,
                r#"{"error":"invalid_request","message":"x"}"#.into(),
            ),
        ]
    };
    let (hub, _, head) = serve_with_head(routes(style_review_run("style_review", "reviewer")));
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    pin_repository_skill(&fx);
    let out = fx.stop(false);
    assert_eq!(out["decision"], "block", "{out}");
    let reason = out["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("Do the style_review step.")
            && reason.contains("agentscm skill stop --release"),
        "{reason}"
    );
    // A run of a skill this checkout does not pin never blocks.
    let mut other: Value = serde_json::from_str(&style_review_run("x", "author")).unwrap();
    other["skill"]["name"] = json!("elsewhere");
    let (hub, _, head) = serve_with_head(routes(other.to_string()));
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    pin_repository_skill(&fx);
    assert_eq!(fx.stop(false), json!({}));
}

#[test]
fn a_recorded_review_releases_only_the_reviewer_session_from_the_authors_step() {
    let (hub, seen, head) = serve_with_head(vec![
        ("by-branch", 200, style_review_run("fix", "author")),
        ("evidence", 200, style_review_run("fix", "author")),
        (
            "PUT",
            400,
            r#"{"error":"invalid_request","message":"x"}"#.into(),
        ),
    ]);
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    pin_repository_skill(&fx);
    assert_eq!(fx.stop_as("reviewer", false)["decision"], "block");
    fx.ok(&[
        "evidence",
        "--skill",
        "style-review",
        "--gate",
        "style_review",
        "--kind",
        "independent_review",
        "--summary",
        "reviewed",
        "--session",
        "reviewer",
        // An ordinary evidence call's relative data folder must not matter.
        "--data-dir",
        ".agentscm",
    ]);
    assert!(
        !fx.root.join(".agentscm").exists(),
        "no marker inside the repository"
    );
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|r| r.contains("\"session\":\"reviewer\""))
    );
    assert_eq!(fx.stop_as("reviewer", false), json!({}));
    // The author's session in the same checkout is still held at its own step.
    assert_eq!(fx.stop_as("author", false)["decision"], "block");
    // A review recorded without a session releases nobody.
    fx.ok(&[
        "evidence",
        "--skill",
        "style-review",
        "--gate",
        "style_review",
        "--kind",
        "independent_review",
        "--summary",
        "again",
    ]);
    assert_eq!(fx.stop_as("someone", false)["decision"], "block");
}

/// A run whose review gate holds an `independent_review` recorded by session `reviewer` (as the
/// MCP tool does, with no local marker) and whose author `fix` gate is current or done.
fn reviewed_run(fix_done: bool) -> String {
    let review = json!({"id": "style_review", "state": "done", "by": "reviewer",
        "enforce": ["stop"], "min_assurance": "self_reported", "assurance": "self_reported",
        "evidence": [{"id": "e1", "session": "reviewer", "agent": "claude", "recorded_at": 1,
            "gate": "style_review", "kind": "independent_review", "head_sha": "@HEAD@",
            "assurance": "self_reported", "summary": "reviewed",
            "detail": {"findings": [{"id": "f1", "blocking": true, "summary": "fix me"}]}}]});
    let fix = json!({"id": "fix", "state": if fix_done { "done" } else { "current" },
        "by": "author", "enforce": ["stop"], "min_assurance": "self_reported",
        "assurance": null, "evidence": []});
    json!({"run_id": "r2", "repo": "acme/widgets", "branch": "feat/x", "pull_request": 41,
        "head_sha": "@HEAD@", "state": "open",
        "skill": {"name": "style-review", "workflow_version": 1, "sha256": "0".repeat(64)},
        "params": {}, "current_gate": if fix_done { "ci" } else { "fix" },
        "next_action": "Resolve the findings.", "blocks_finish": !fix_done,
        "gates": [review, fix], "stale_evidence": [], "updated_at": 1})
    .to_string()
}

#[test]
fn a_review_recorded_through_mcp_releases_the_reviewer_but_not_the_author() {
    let put = (
        "PUT",
        400,
        r#"{"error":"invalid_request","message":"x"}"#.to_string(),
    );
    let (hub, _, head) =
        serve_with_head(vec![("by-branch", 200, reviewed_run(false)), put.clone()]);
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    pin_repository_skill(&fx);
    // No `agentscm skill evidence` call here, so there is no local reviewer marker.
    assert_eq!(fx.stop_as("reviewer", false), json!({}));
    assert_eq!(fx.stop_as("author", false)["decision"], "block");
    assert_eq!(fx.stop_as("someone", false)["decision"], "block");
    // Once the author's fix gate is done, nothing blocks the author either.
    let (hub, _, head) = serve_with_head(vec![("by-branch", 200, reviewed_run(true)), put]);
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    pin_repository_skill(&fx);
    assert_eq!(fx.stop_as("author", false), json!({}));
}

#[test]
fn stop_with_no_lock_makes_no_hub_request_and_says_nothing() {
    let (hub, seen) = serve(vec![("by-branch", 200, style_review_run("fix", "author"))]);
    let fx = fixture(&hub);
    fx.feature_branch();
    let payload = json!({"hook_event_name": "Stop", "session_id": "s1", "cwd": fx.root,
        "stop_hook_active": false})
    .to_string();
    let out = fx.run(&["stop", "--agent", "claude"], &payload);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        json!({})
    );
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn stop_allows_within_the_hook_limit_when_the_hub_never_answers() {
    // The listener accepts and says nothing: every Hub call would wait for its own 5 seconds.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let hub = format!("http://{}", listener.local_addr().unwrap());
    let held = std::thread::spawn(move || {
        let mut open = Vec::new();
        for stream in listener.incoming().take(4) {
            open.push(stream);
        }
        std::thread::sleep(Duration::from_secs(12));
    });
    let fx = fixture(&hub);
    fx.feature_branch();
    fx.ok(&["add", "pr-gate"]);
    let started = std::time::Instant::now();
    let payload = json!({"hook_event_name": "Stop", "session_id": "s1", "cwd": fx.root,
        "stop_hook_active": false})
    .to_string();
    let out = fx.run(&["stop", "--agent", "claude"], &payload);
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        json!({})
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("not blocking"));
    drop(held);
}

#[test]
fn stop_releases_when_branch_work_is_paused_or_stopped() {
    let paused_work = json!({
        "items": [{
            "id": "wrk_1",
            "title": "Stopped work",
            "state": "paused",
            "lead_agent": "claude",
            "owner": "owner",
            "branch": "feat/x",
            "source_issue": null,
            "updated_at": 100,
            "created_at": 90
        }],
        "next_cursor": null,
        "complete": true
    })
    .to_string();
    let (hub, _, head) = serve_with_head(vec![
        ("by-branch", 200, run_json("fix", true)),
        ("/v1/hub/standup/work", 200, paused_work),
    ]);
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    fx.ok(&["add", "pr-gate"]);
    assert_eq!(fx.stop(false), json!({}));

    // Active Work on the same branch keeps blocking.
    let active_work = json!({
        "items": [{
            "id": "wrk_2",
            "title": "Active work",
            "state": "active",
            "lead_agent": "claude",
            "owner": "owner",
            "branch": "feat/x",
            "source_issue": null,
            "updated_at": 200,
            "created_at": 190
        }],
        "next_cursor": null,
        "complete": true
    })
    .to_string();
    let (hub, _, head) = serve_with_head(vec![
        ("by-branch", 200, run_json("fix", true)),
        ("/v1/hub/standup/work", 200, active_work),
    ]);
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    fx.ok(&["add", "pr-gate"]);
    assert_eq!(fx.stop(false)["decision"], "block");

    // Incomplete work_search pages never release the hook.
    let incomplete_work = json!({
        "items": [{
            "id": "wrk_1",
            "title": "Stopped work",
            "state": "paused",
            "lead_agent": "claude",
            "owner": "owner",
            "branch": "feat/x",
            "source_issue": null,
            "updated_at": 100,
            "created_at": 90
        }],
        "next_cursor": null,
        "complete": false
    })
    .to_string();
    let (hub, _, head) = serve_with_head(vec![
        ("by-branch", 200, run_json("fix", true)),
        ("/v1/hub/standup/work", 200, incomplete_work),
    ]);
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    fx.ok(&["add", "pr-gate"]);
    assert_eq!(fx.stop(false)["decision"], "block");
}

#[test]
fn stop_release_with_branch_flag_resolves_named_branch_commit() {
    let (hub, _, head) = serve_with_head(vec![("by-branch", 200, run_json("fix", true))]);
    let fx = fixture(&hub);
    let feat_head = fx.feature_branch();
    *head.lock().unwrap() = feat_head.clone();
    fx.ok(&["add", "pr-gate"]);

    // Switch back to main, then release feat/x by name.
    git(&fx.root, &["checkout", "--quiet", "main"]);
    let printed = fx.ok(&["stop", "--release", "--branch", "feat/x"]);
    assert!(printed.contains(&feat_head[..7]), "{printed}");

    // Unknown branch fails.
    assert!(
        !fx.run(&["stop", "--release", "--branch", "does-not-exist"], "")
            .status
            .success()
    );

    // Switching back to feat/x is released at feat_head.
    git(&fx.root, &["checkout", "--quiet", "feat/x"]);
    assert_eq!(fx.stop(false), json!({}));
}

#[test]
fn stop_release_flag_defers_current_head_and_resumes_on_new_commit() {
    let (hub, seen, head) = serve_with_head(vec![("by-branch", 200, run_json("fix", true))]);
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    fx.ok(&["add", "pr-gate"]);
    assert_eq!(fx.stop(false)["decision"], "block");

    let printed = fx.ok(&["stop", "--release", "--reason", "owner paused branch"]);
    assert!(
        printed.contains("Released stop hook for branch feat/x")
            && printed.contains("owner deferral"),
        "{printed}"
    );
    let before = seen.lock().unwrap().len();
    assert_eq!(fx.stop(false), json!({}));
    assert_eq!(
        seen.lock().unwrap().len(),
        before,
        "released HEAD must not hit the Hub"
    );

    // Making a new commit resumes enforcement.
    std::fs::write(fx.root.join("c.txt"), "c").unwrap();
    git(&fx.root, &["add", "."]);
    git(&fx.root, &["commit", "--quiet", "-m", "next"]);
    let new_head = Command::new("git")
        .current_dir(&fx.root)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    *head.lock().unwrap() = String::from_utf8_lossy(&new_head.stdout).trim().to_owned();
    assert_eq!(fx.stop(false)["decision"], "block");
}

#[test]
fn stop_eight_attempt_cap_stays_released_across_new_user_turns_until_new_commit() {
    let (hub, _, head) = serve_with_head(vec![("by-branch", 200, run_json("fix", true))]);
    let fx = fixture(&hub);
    *head.lock().unwrap() = fx.feature_branch();
    fx.ok(&["add", "pr-gate"]);
    assert_eq!(fx.stop(false)["decision"], "block");
    for _ in 1..8 {
        assert_eq!(fx.stop(true)["decision"], "block");
    }
    let out = fx.stop(true);
    assert_eq!(out["continue"], false);
    let reason = out["stopReason"].as_str().unwrap();
    assert!(
        reason.contains("8 automatic attempts") && reason.contains("agentscm skill stop --release"),
        "{reason}"
    );

    // A subsequent user turn (`stop_hook_active: false`) on the same HEAD stays released.
    assert_eq!(fx.stop(false), json!({}));

    // A new commit on the branch resumes enforcement.
    std::fs::write(fx.root.join("d.txt"), "d").unwrap();
    git(&fx.root, &["add", "."]);
    git(&fx.root, &["commit", "--quiet", "-m", "resumed"]);
    let new_head = Command::new("git")
        .current_dir(&fx.root)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    *head.lock().unwrap() = String::from_utf8_lossy(&new_head.stdout).trim().to_owned();
    assert_eq!(fx.stop(false)["decision"], "block");
}
