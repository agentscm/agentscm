//! Two agents, one file, a real hub: a Claude Code HTTP-hook request announces the file, then the
//! real `agentscm hook cursor` client for a second token is told to stop. Also the repository
//! guard: a token used for another repository records nothing. And the connected client in a
//! checkout where a merge stopped on a conflict: the conflicted file is not checked.
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use agentscm::backend::LocalBackend;
use agentscm::hub::store::{self, ForgeIdentity, Store, mint_agent_token};
use agentscm::hub::{HubState, router};
use serde_json::Value;
use tempfile::TempDir;

const REPO: &str = "acme/widgets";
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/hub_hooks");

fn token(store: &dyn Store, user_id: i64) -> String {
    let identity = ForgeIdentity {
        provider: "github".into(),
        host: "github.com".into(),
        user_id,
    };
    let user = store
        .upsert_user(&identity, &format!("user{user_id}"))
        .unwrap();
    mint_agent_token(store, &user.id, "agent", REPO, 3600)
        .unwrap()
        .1
        .expose()
        .to_owned()
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(Path::new(FIXTURES).join(format!("{name}.json"))).unwrap()
}

/// Runs `agentscm hook <agent>` for `secret` against `hub`, with a clean environment.
fn agent_hook(agent: &str, hub: &str, repo: &str, secret: &str, payload: &str) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .args(["hook", agent, "--hub-url", hub, "--repo", repo])
        .env_clear()
        .envs(std::env::var_os("SystemRoot").map(|v| ("SystemRoot", v)))
        .env("AGENTSCM_HUB_TOKEN", secret)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Exactly what the generated Claude Code hook sends for an edit: bearer header, the repository
/// guard, and the raw PreToolUse payload (no project-root header; the hub uses the payload's cwd).
async fn claude_edit(hub: &str, secret: &str) -> Value {
    let reply = reqwest::Client::new()
        .post(format!("{hub}/v1/hub/hook/claude?repo={REPO}"))
        .bearer_auth(secret)
        .header("content-type", "application/json")
        .body(fixture("claude-PreToolUse-Edit"))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    serde_json::from_slice(&reply).unwrap()
}

/// A hub on loopback with its SQLite store under `dir`: the store and the hub's URL.
async fn serve(dir: &TempDir) -> (Arc<dyn Store>, String) {
    let store = store::open(&format!(
        "sqlite://{}",
        dir.path().join("hub.sqlite").display()
    ))
    .unwrap();
    let objects = LocalBackend::open(dir.path().join("objects")).unwrap();
    let app = router(HubState::new(store.clone(), Arc::new(objects)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (store, hub)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_http_hook_then_a_cursor_hook_on_the_same_file_gets_a_stop() {
    let dir = TempDir::new().unwrap();
    let (store, hub) = serve(&dir).await;
    let (claude, cursor) = (token(&*store, 1), token(&*store, 2));

    // A hook-only session with no MCP connection is never refused with `WORK_UNDECLARED`.
    let hook_only = token(&*store, 3);
    let allowed = claude_edit(&hub, &hook_only).await;
    assert!(
        allowed.get("hookSpecificOutput").is_none(),
        "hook-only session should not be refused: {allowed}"
    );
    let ended = reqwest::Client::new()
        .post(format!("{hub}/v1/hub/hook/claude?repo={REPO}"))
        .bearer_auth(&hook_only)
        .header("content-type", "application/json")
        .body(fixture("claude-SessionEnd"))
        .send()
        .await
        .unwrap();
    assert_eq!(ended.status(), 200);

    // Once MCP has initialized, an undeclared session's first edit of an unheld file is refused
    // once with `WORK_UNDECLARED`, and the repeat passes.
    let init = reqwest::Client::new()
        .post(format!("{hub}/mcp"))
        .bearer_auth(&claude)
        .header("content-type", "application/json")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"claude-code","version":"1.0"}}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(init.status(), 200);
    let refused = claude_edit(&hub, &claude).await;
    assert!(refused.to_string().contains("WORK_UNDECLARED"), "{refused}");
    let reply = claude_edit(&hub, &claude).await;
    assert!(reply.get("hookSpecificOutput").is_none(), "{reply}");

    let (hub_url, secret, payload) = (hub.clone(), cursor.clone(), fixture("cursor-postToolUse"));
    let warned = tokio::task::spawn_blocking(move || {
        agent_hook("cursor", &hub_url, REPO, &secret, &payload)
    })
    .await
    .unwrap();
    let text = warned["additional_context"].as_str().unwrap();
    assert!(
        text.contains("another session is working on src/widget.rs; this edit is allowed"),
        "{warned}"
    );
    assert!(warned.get("permission").is_none(), "{warned}");

    // A generic client reaches the Hub's generic route by address too, and gets its own reply.
    let (hub_url, secret) = (hub.clone(), token(&*store, 4));
    let payload = r#"{"hook_event_name":"BeforeTool","session_id":"g","cwd":"/work/acme-widgets",
        "tool_name":"write_file","tool_input":{"file_path":"src/widget.rs","content":"x"}}"#;
    let gemini =
        tokio::task::spawn_blocking(move || agent_hook("gemini", &hub_url, REPO, &secret, payload))
            .await
            .unwrap();
    let text = gemini["systemMessage"].as_str().unwrap_or_default();
    assert!(
        text.contains("another session is working on src/widget.rs"),
        "{gemini}"
    );

    // A token for another repository than the guard names records nothing.
    let (hub_url, payload) = (hub.clone(), fixture("cursor-postToolUse"));
    let guarded = tokio::task::spawn_blocking(move || {
        agent_hook("cursor", &hub_url, "other/repo", &cursor, &payload)
    })
    .await
    .unwrap();
    let text = guarded["additional_context"].as_str().unwrap();
    assert!(
        text.contains("coordination unknown") && !text.contains("already working"),
        "{guarded}"
    );
}

/// Runs `agentscm hook claude` for `secret` against `hub`, with a clean environment and its
/// once-per-session notes kept under `config`.
#[cfg(unix)]
fn claude_hook(hub: &str, secret: &str, config: &Path, payload: &Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .args(["hook", "claude", "--hub-url", hub, "--repo", REPO])
        .env_clear()
        .env("AGENTSCM_HOOK_MODE", "verbose")
        .env("AGENTSCM_HUB_TOKEN", secret)
        .env("XDG_CONFIG_HOME", config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(payload.to_string().as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    serde_json::from_slice(&output.stdout).unwrap()
}

/// `--hub-url` routing sends the agent's own paths with the checkout root beside them. A second
/// agent that reaches the checkout through a symlink is still refused the first agent's file, and
/// an edit through an in-repository symlink, which the Hub would file under another path, gets
/// "coordination unknown" instead of an empty reply.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_url_hook_through_a_symlink_is_refused_a_held_file() {
    let dir = TempDir::new().unwrap();
    let store = store::open(&format!(
        "sqlite://{}",
        dir.path().join("hub.sqlite").display()
    ))
    .unwrap();
    let objects = LocalBackend::open(dir.path().join("objects")).unwrap();
    let app = router(HubState::new(store.clone(), Arc::new(objects)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (first, second) = (token(&*store, 1), token(&*store, 2));

    let real = dir.path().join("checkout");
    std::fs::create_dir_all(real.join(".git")).unwrap();
    std::fs::create_dir_all(real.join("src")).unwrap();
    let real = real.canonicalize().unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    std::os::unix::fs::symlink("src", real.join("lnk")).unwrap();
    let edit = |session: &str, cwd: &Path, file: &Path| {
        serde_json::json!({"session_id": session, "cwd": cwd, "hook_event_name": "PreToolUse",
            "tool_name": "Edit", "tool_input": {"file_path": file}})
    };
    let config = dir.path().join("config");
    let run = |secret: &str, payload: Value| {
        let (hub, secret, config) = (hub.clone(), secret.to_owned(), config.clone());
        tokio::task::spawn_blocking(move || claude_hook(&hub, &secret, &config, &payload))
    };

    // The first agent takes the file (its first edit is refused once for undeclared Work).
    let held = edit("a1", &real, &real.join("src/widget.rs"));
    run(&first, held.clone()).await.unwrap();
    let reply = run(&first, held).await.unwrap();
    assert!(reply.get("hookSpecificOutput").is_none(), "{reply}");

    // The second reaches the same file through the symlink and is allowed with a one-time live-hold note.
    let noted = run(&second, edit("b1", &alias, &alias.join("src/widget.rs")))
        .await
        .unwrap();
    let out = &noted["hookSpecificOutput"];
    assert_ne!(out["permissionDecision"], "deny", "{noted}");
    let context = out["additionalContext"].as_str().unwrap();
    assert!(
        context.contains("another session is working on src/widget.rs; this edit is allowed")
            && context.contains("src/widget.rs"),
        "{noted}"
    );

    // Every edit through the in-repository symlink says coordination is unknown, not only the
    // session's first, and none claims anything about later edits.
    for _ in 0..2 {
        let unplaced = run(&second, edit("b2", &real, &real.join("lnk/widget.rs")))
            .await
            .unwrap();
        let text = unplaced["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default();
        assert!(
            text.contains("coordination unknown (edit path not matched to the checkout)")
                && !text.contains("Later edits"),
            "{unplaced}"
        );
    }
}

/// The connected `agentscm hook claude` in a checkout where a merge stopped on a conflict.
#[cfg(unix)]
mod conflict {
    use std::os::unix::fs::PermissionsExt;

    use agentscm::hub::store::{agent_token_digest, unix_now};
    use agentscm::hub::work::{WorkItem, WorkRole, WorkStart};
    use serde_json::json;

    use super::*;

    const DENY: &str = "/hookSpecificOutput/permissionDecisionReason";

    /// Runs Git in `root` with a fixed identity and no user configuration; false when it fails.
    fn git(root: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    fn token_id(store: &dyn Store, secret: &str) -> String {
        let digest = agent_token_digest(secret).unwrap();
        let principal = store.authenticate(&digest, unix_now()).unwrap();
        principal.unwrap().token_id
    }

    /// Active Work that `session` of `secret`'s token leads over `scope`.
    fn lead_work(store: &dyn Store, secret: &str, session: &str, scope: &[&str]) -> WorkItem {
        let start = WorkStart {
            issue_choice: None,
            work_id: None,
            source: None,
            request_key: None,
            title: format!("{session}'s task"),
            description: None,
            session: session.into(),
            role: WorkRole::Lead,
            scope: scope.iter().map(|path| (*path).to_owned()).collect(),
            branch: None,
            worktree: None,
            checkout_id: None,
            next_action: None,
            depends_on: Vec::new(),
            related_work: Vec::new(),
            takeover_generation: None,
            preflight: None,
        };
        let started = store.work_start_auto(&token_id(store, secret), &start, unix_now());
        started.unwrap().item
    }

    /// The reply of the connected client to the resolver's call of `tool` in `root`.
    async fn client_edit(config: &Path, root: &Path, tool: &str, input: Value) -> Value {
        let payload = json!({"hook_event_name": "PreToolUse", "session_id": "resolver",
            "cwd": root, "tool_name": tool, "tool_input": input});
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentscm"));
        command
            .args(["hook", "claude", "--client-connection"])
            .env_clear()
            .env("AGENTSCM_HOOK_MODE", "verbose")
            .env("XDG_CONFIG_HOME", config)
            .env("HOME", config)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let run = move || {
            let mut child = command.spawn().unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(payload.to_string().as_bytes()).unwrap();
            drop(stdin);
            let output = child.wait_with_output().unwrap();
            assert_eq!(output.status.code(), Some(0));
            serde_json::from_slice(&output.stdout).unwrap()
        };
        tokio::task::spawn_blocking(run).await.unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unresolved_conflict_is_edited_unchecked_and_other_paths_are_still_checked() {
        let dir = TempDir::new().unwrap();
        let (store, hub) = serve(&dir).await;
        let (holder, resolver) = (token(&*store, 1), token(&*store, 2));
        // Another agent's Work holds both files. The resolver leads Work that covers neither, so
        // its edit of either is refused on every attempt.
        let held = lead_work(&*store, &holder, "holder", &["docs/guide.md", "notes.md"]);

        // The resolver's checkout: both sides changed docs/guide.md, so the merge stops on it.
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        assert!(git(&root, &["init", "--quiet", "--initial-branch=main"]));
        let origin = "https://github.com/acme/widgets.git";
        assert!(git(&root, &["remote", "add", "origin", origin]));
        std::fs::write(root.join("notes.md"), "the same on both sides\n").unwrap();
        for side in ["main", "theirs", "ours"] {
            if side != "main" {
                assert!(git(&root, &["checkout", "--quiet", "-b", side, "main"]));
            }
            std::fs::write(root.join("docs/guide.md"), side).unwrap();
            assert!(git(&root, &["add", "."]));
            assert!(git(&root, &["commit", "--quiet", "-m", side]));
        }
        assert!(!git(&root, &["merge", "theirs"]));
        let root = root.canonicalize().unwrap();

        let config = dir.path().join("config");
        std::fs::create_dir_all(config.join("agentscm")).unwrap();
        let secret = dir.path().join("client.token");
        std::fs::write(&secret, format!("{resolver}\n")).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let saved = json!({"version": 1, "connections": [{"root": root,
            "origin_host": "github.com", "hub": hub, "repo": REPO, "token_file": secret}]});
        let connections = config.join("agentscm/connections.json");
        std::fs::write(connections, saved.to_string()).unwrap();
        crate::connected_writer::request(
            &root,
            &hub,
            &secret,
            "start",
            &json!({"request_key": "resolve-conflicts", "title": "Resolve merge conflicts", "session": "resolver", "scope": ["src/own.rs"]}),
        );

        let edit = |file: &str| client_edit(&config, &root, "Edit", json!({"file_path": file}));
        let reason = |reply: &Value| {
            reply
                .pointer(DENY)
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let said = |reply: &Value| {
            let context = reply["hookSpecificOutput"]["additionalContext"].as_str();
            context.is_some_and(|text| text.starts_with(
                "AgentSCM: unresolved Git conflict in docs/guide.md in this checkout, so this edit was not checked"
            ))
        };

        // While the conflict is unresolved, the edit that resolves it runs and says why.
        let passed = edit("docs/guide.md").await;
        assert!(reason(&passed).is_none() && said(&passed), "{passed}");
        // It took, extended and weakened nothing: the holder's Work is as it was, and no session
        // holds a file.
        let unchanged = store.work_get(&token_id(&*store, &holder), &held.id, unix_now());
        assert_eq!(unchanged.unwrap().as_ref(), Some(&held));
        assert!(
            store
                .live_intents(&crate::repository_scope::github(REPO, None), unix_now(), 10)
                .unwrap()
                .iter()
                .all(|hold| hold.id.starts_with("wrk_"))
        );

        // A held file with no conflict is refused as ever in the same merge, alone or in one
        // patch with the conflicted file.
        let unlinked = "EDIT_UNLINKED: this edit was not applied";
        let refused = edit("notes.md").await;
        assert!(
            reason(&refused).is_some_and(|text| text.contains(unlinked)),
            "{refused}"
        );
        let patch = "*** Begin Patch\n*** Update File: docs/guide.md\n*** Update File: notes.md\n*** End Patch";
        let refused = client_edit(&config, &root, "apply_patch", json!(patch)).await;
        let only_notes = r#"a scope that adds ["notes.md"]"#;
        assert!(
            reason(&refused).is_some_and(|text| text.contains(only_notes)),
            "{refused}"
        );
        assert!(said(&refused), "{refused}");

        // Once the merge is over, so is the exception.
        assert!(git(&root, &["merge", "--abort"]));
        let refused = edit("docs/guide.md").await;
        assert!(
            reason(&refused).is_some_and(|text| text.contains(unlinked)),
            "{refused}"
        );
    }
}

/// Runs `agentscm work start` in `cwd` with `request` on standard input, the Hub URL and one
/// token variable.
fn work_start(cwd: &Path, hub: &str, token: (&str, &str), request: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .current_dir(cwd)
        .args(["work", "start", "--request", "-"])
        .env_clear()
        .envs(std::env::var_os("SystemRoot").map(|v| ("SystemRoot", v)))
        .env("HOME", cwd)
        .env("XDG_CONFIG_HOME", cwd)
        .env("AGENTSCM_HUB_URL", hub)
        .env(token.0, token.1)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// The `WORK_UNDECLARED` refusal's CLI recovery works as printed, with either token variable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_work_undeclared_refusals_work_start_succeeds_as_printed() {
    let dir = TempDir::new().unwrap();
    let (store, hub) = serve(&dir).await;
    let secret = token(&*store, 1);
    let init = reqwest::Client::new()
        .post(format!("{hub}/mcp"))
        .bearer_auth(&secret)
        .header("content-type", "application/json")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"claude-code","version":"1.0"}}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(init.status(), 200);
    let refused = claude_edit(&hub, &secret).await;
    let reason = refused
        .pointer("/hookSpecificOutput/permissionDecisionReason")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    assert!(reason.contains("WORK_UNDECLARED"), "{refused}");
    let request = reason
        .split_once("`agentscm work start` inside this file's checkout with ")
        .and_then(|(_, rest)| rest.split_once(" on standard input"))
        .map(|(json, _)| json.to_owned())
        .unwrap_or_else(|| panic!("no work start JSON in {reason}"));

    let token_file = dir.path().join("agent.token");
    std::fs::write(&token_file, &secret).unwrap();
    let token_file = token_file.display().to_string();
    for variable in [
        ("AGENTSCM_HUB_TOKEN_FILE", token_file),
        ("AGENTSCM_HUB_TOKEN", secret.clone()),
    ] {
        let (cwd, hub, input) = (dir.path().to_owned(), hub.clone(), request.clone());
        let output = tokio::task::spawn_blocking(move || {
            work_start(&cwd, &hub, (variable.0, &variable.1), &input)
        })
        .await
        .unwrap();
        assert!(
            output.status.success(),
            "{request} with {}: {}",
            variable.0,
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
