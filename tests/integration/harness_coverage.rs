//! What each coding agent gets, end to end: one test for each row of the coverage table in
//! docs/agents.md. Each test runs the command `client setup` installs for that agent
//! (`agentscm --no-telemetry hook <agent> --client-connection`) with the payloads its host
//! sends, against a real Hub, and fails when a claim in that row stops being true. Which events
//! setup installs for each agent is pinned by the wiring tests in `src/client_setup.rs` and
//! `src/client_plugin.rs`. A recorded wait is shown by the Hub only after 60 seconds, so these
//! tests check that a wait is accepted and never answered; the Hub's own hook tests cover what
//! it records.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use agentscm::backend::LocalBackend;
use agentscm::hub::store::{
    self, ForgeIdentity, Store, agent_token_digest, mint_agent_token, unix_now,
};
use agentscm::hub::work::{WorkRole, WorkStart};
use agentscm::hub::{HubState, router};
use serde_json::{Value, json};
use tempfile::TempDir;

const REPO: &str = "acme/widgets";
/// The native session of the agent under test.
const SESSION: &str = "11111111-2222-3333-4444-555555555555";
/// Where Claude Code, Codex and Gemini CLI take context from a hook.
const HOOK_CONTEXT: &str = "/hookSpecificOutput/additionalContext";
/// The file the agent under test leads Work on when a coordination request waits for it.
const LED: &str = "src/widget.rs";

/// A Hub, a checkout connected to it, and two agent tokens: the agent under test and another
/// person's agent.
struct Bench {
    runtime: tokio::runtime::Runtime,
    hub: String,
    store: Arc<dyn Store>,
    home: TempDir,
    root: PathBuf,
    own: String,
    other: String,
}

impl Bench {
    fn start() -> Self {
        let home = TempDir::new().unwrap();
        let store = store::open(&format!(
            "sqlite://{}",
            home.path().join("hub.sqlite").display()
        ))
        .unwrap();
        let objects = LocalBackend::open(home.path().join("objects")).unwrap();
        let app = router(HubState::new(store.clone(), Arc::new(objects)));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let hub = format!("http://{}", listener.local_addr().unwrap());
        runtime.spawn(async move { axum::serve(listener, app).await });
        let secret = |user_id: i64| {
            let identity = ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id,
            };
            let user = store
                .upsert_user(&identity, &format!("user{user_id}"))
                .unwrap();
            mint_agent_token(&*store, &user.id, "agent", REPO, 3600)
                .unwrap()
                .1
                .expose()
                .to_owned()
        };
        let (own, other) = (secret(1), secret(2));

        let root = home.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        for args in [
            &["init", "--quiet"][..],
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/acme/widgets.git",
            ],
        ] {
            let done = Command::new("git")
                .current_dir(&root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "{}",
                String::from_utf8_lossy(&done.stderr)
            );
        }
        let root = root.canonicalize().unwrap();
        let config = home.path().join("config/agentscm");
        std::fs::create_dir_all(&config).unwrap();
        let token = home.path().join("client.token");
        std::fs::write(&token, format!("{own}\n")).unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let saved = json!({"version": 1, "connections": [{"root": root, "origin_host": "github.com",
            "hub": hub, "repo": REPO, "token_file": token}]});
        std::fs::write(config.join("connections.json"), saved.to_string()).unwrap();
        Self {
            runtime,
            hub,
            store,
            home,
            root,
            own,
            other,
        }
    }

    /// Runs the command `client setup` installs for `agent` with one payload from its host and
    /// returns what the host reads back.
    fn hook(&self, agent: &str, payload: &Value) -> Value {
        self.hook_in(agent, payload, Path::new("."))
    }

    /// [`Self::hook`], with the hook started in `dir`, as a host starts it in its folder.
    fn hook_in(&self, agent: &str, payload: &Value, dir: &Path) -> Value {
        self.hook_env(agent, payload, dir, &[])
    }

    /// [`Self::hook_in`], with variables the host sets for its hooks.
    fn hook_env(&self, agent: &str, payload: &Value, dir: &Path, vars: &[(&str, &str)]) -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
            .current_dir(dir)
            .args(["--no-telemetry", "hook", agent, "--client-connection"])
            .env_clear()
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("HOME", self.home.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .envs(vars.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{agent}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
            panic!(
                "{agent} printed {}",
                String::from_utf8_lossy(&output.stdout)
            )
        });
        for pointer in [
            HOOK_CONTEXT,
            "/additionalContext",
            "/additional_context",
            "/context",
            "/systemMessage",
            "/hookSpecificOutput/permissionDecisionReason",
            "/permissionDecisionReason",
            "/reason",
        ] {
            if let Some(message) = reply.pointer(pointer).and_then(Value::as_str) {
                eprintln!("{agent} {pointer}: {} UTF-8 bytes", message.len());
                assert!(
                    message.encode_utf16().count() <= agentscm::hub::hook::CONTEXT_LIMIT,
                    "{agent} {pointer}"
                );
            }
        }
        reply
    }

    /// One request straight to the Hub as `secret`, as a client with no AgentSCM hook sends it.
    fn post(&self, path: &str, secret: &str, body: &Value) -> Value {
        let url = format!("{}{path}", self.hub);
        let bytes = self.runtime.block_on(async {
            reqwest::Client::new()
                .post(url)
                .bearer_auth(secret)
                .header("content-type", "application/json")
                .body(body.to_string())
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
        });
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Another person's session announces an edit of `file`, so it holds that file.
    fn other_holds(&self, file: &str) {
        // Through the generic hook, so `held_through` never counts it as the agent under test's.
        let edit = json!({"agent": "other", "session": "other-session", "event": "check",
            "cwd": "/r", "paths": [format!("/r/{file}")]});
        let path = format!("/v1/hub/hook/generic?repo={REPO}");
        let reply = self.post(&path, &self.other, &edit);
        assert_ne!(reply["status"], "unknown", "{reply}");
    }

    /// The files the Hub lists as held through `agent`'s hooks.
    fn held_through(&self, agent: &str) -> Vec<String> {
        // Protects: the hook's edit is recorded as coming through that agent's hook. Other
        // routes the same hold also came through may be listed beside it.
        let via = format!("hook:{agent}");
        self.store
            .live_intents(&crate::repository_scope::github(REPO, None), unix_now(), 10)
            .unwrap()
            .into_iter()
            .filter(|intent| intent.via.contains(&via))
            .flat_map(|intent| intent.paths)
            .collect()
    }

    /// The agent under test leads Work on [`LED`], and another agent's overlapping start queues a
    /// coordination request that its session must answer. Returns the request's id.
    fn request(&self) -> String {
        let token_id = |secret: &str| {
            self.store
                .authenticate(&agent_token_digest(secret).unwrap(), unix_now())
                .unwrap()
                .unwrap()
                .token_id
        };
        let start = |key: &str, session: &str| WorkStart {
            issue_choice: None,
            work_id: None,
            source: None,
            request_key: Some(key.into()),
            title: key.into(),
            description: None,
            session: session.into(),
            role: WorkRole::Lead,
            scope: vec![LED.into()],
            branch: None,
            worktree: None,
            checkout_id: None,
            next_action: None,
            depends_on: Vec::new(),
            related_work: Vec::new(),
            takeover_generation: None,
            preflight: None,
        };
        crate::connected_writer::request(
            &self.root,
            &self.hub,
            &self.home.path().join("client.token"),
            "start",
            &serde_json::to_value(start("hold-widget", SESSION)).unwrap(),
        );
        agentscm::hub::store::seed_start_coordination_request(
            &*self.store,
            &token_id(&self.other),
            &start("needs-widget", "other-session"),
            unix_now(),
        )
        .unwrap()
        .id
    }

    /// The text of one MCP tool call's result, for a client that has only the Hub's MCP server.
    fn tool(&self, secret: &str, name: &str, arguments: Value) -> String {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        let reply = self.post("/mcp", secret, &call);
        text(&reply, "/result/content/0/text").to_owned()
    }

    fn file(&self, name: &str) -> String {
        self.root.join(name).to_str().unwrap().to_owned()
    }
}

fn text<'a>(reply: &'a Value, pointer: &str) -> &'a str {
    reply
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("no {pointer} in {reply}"))
}

/// Rules at session start: the context names the native session and carries every required rule.
fn carries_rules(reply: &Value, pointer: &str) {
    let context = text(reply, pointer);
    assert!(context.contains(SESSION), "{reply}");
    assert!(agentscm::hub::agent_rules::carries_all(context), "{reply}");
}

/// Claude Code reads the rules in the MCP server's instructions, so its start context names the
/// session and leaves them out.
fn names_session_only(reply: &Value, pointer: &str) {
    let context = text(reply, pointer);
    assert!(context.contains(SESSION), "{reply}");
    assert!(!context.contains("Required AgentSCM rules"), "{reply}");
    assert!(
        context.contains("agentscm MCP server's instructions"),
        "{reply}"
    );
}

/// A subagent's edit under its parent's session: it is not refused, and the note it gets points
/// at the lead session without handing it the request addressed to that session.
fn under_parent(reply: &Value, request: &str) -> bool {
    reply
        .pointer("/hookSpecificOutput/permissionDecision")
        .is_none()
        && !text(reply, HOOK_CONTEXT).contains(request)
}

/// An answer that cannot refuse: it carries no field any supported host reads as a refusal or a
/// stop. Protects the rows whose notes never refuse an edit, without pinning which other
/// fields, such as a note, the answer has.
fn cannot_refuse(reply: &Value) {
    for field in ["/permission", "/decision", "/permissionDecision"] {
        assert!(reply.pointer(field).is_none(), "{field}: {reply}");
    }
    assert!(
        reply
            .pointer("/hookSpecificOutput/permissionDecision")
            .is_none(),
        "{reply}"
    );
    assert_ne!(reply.get("continue"), Some(&json!(false)), "{reply}");
}

/// A wait is reported to the Hub and never answered: the host reads back nothing.
fn says_nothing(reply: &Value) {
    assert_eq!(*reply, json!({}));
}

/// Session end is reported: the file the session announced is held, and the end releases it.
fn end_releases(bench: &Bench, agent: &str, end: &Value) {
    assert!(
        bench.held_through(agent).contains(&"src/own.rs".to_owned()),
        "{agent}"
    );
    bench.hook(agent, end);
    let held = bench.held_through(agent);
    assert!(held.is_empty(), "{agent} still holds {held:?}");
}

/// A Claude Code or Codex payload: PascalCase event names and snake_case fields.
fn pascal(root: &Path, event: &str) -> Value {
    json!({"hook_event_name": event, "session_id": SESSION, "cwd": root})
}

#[test]
fn claude_code_gets_what_its_row_says() {
    let bench = Bench::start();
    let edit = |bench: &Bench, file: &str| {
        let mut edit = pascal(&bench.root, "PreToolUse");
        edit["tool_name"] = json!("Edit");
        edit["tool_input"] =
            json!({"file_path": bench.file(file), "old_string": "a", "new_string": "b"});
        edit
    };
    let start = bench.hook("claude", &pascal(&bench.root, "SessionStart"));
    if cfg!(unix) {
        let ctx = start
            .pointer(HOOK_CONTEXT)
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(!ctx.contains(SESSION), "{start}");
        assert!(!ctx.contains("branch advisory"), "{start}");
    } else {
        names_session_only(&start, HOOK_CONTEXT);
    }
    // The edit check runs before the write and lets edits through with a one-time live-hold note.
    bench.other_holds("src/held.rs");
    let noted = bench.hook("claude", &edit(&bench, "src/held.rs"));
    cannot_refuse(&noted);
    assert!(
        text(&noted, HOOK_CONTEXT).contains("src/held.rs"),
        "{noted}"
    );
    // Waiting is reported for a permission prompt and for the end of a turn.
    let mut prompt = pascal(&bench.root, "Notification");
    prompt["notification_type"] = json!("permission_prompt");
    says_nothing(&bench.hook("claude", &prompt));
    says_nothing(&bench.hook("claude", &pascal(&bench.root, "Stop")));
    bench.hook("claude", &edit(&bench, "src/own.rs"));
    end_releases(&bench, "claude", &pascal(&bench.root, "SessionEnd"));

    // Messages from the Hub arrive at session start, on each prompt and at an edit as a
    // non-blocking note (never holding the holder's own edits).
    let bench = Bench::start();
    let request = bench.request();
    let started = bench.hook("claude", &pascal(&bench.root, "SessionStart"));
    if cfg!(unix) {
        let ctx = started
            .pointer(HOOK_CONTEXT)
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            !ctx.contains(&request),
            "silent SessionStart must not carry dynamic requests: {started}"
        );
    } else {
        assert!(text(&started, HOOK_CONTEXT).contains(&request), "{started}");
    }
    let prompted = bench.hook("claude", &pascal(&bench.root, "UserPromptSubmit"));
    assert!(
        text(&prompted, HOOK_CONTEXT).contains(&request),
        "{prompted}"
    );
    let noted = bench.hook("claude", &edit(&bench, LED));
    cannot_refuse(&noted);
    assert!(text(&noted, HOOK_CONTEXT).contains(&request), "{noted}");
    // A subagent's call carries its parent's session: its edit is checked under the parent's
    // Work and pointed at the lead session instead of being held.
    let mut subagent = edit(&bench, LED);
    subagent["agent_id"] = json!("a1b2c3");
    subagent["agent_type"] = json!("general-purpose");
    let reply = bench.hook("claude", &subagent);
    assert!(under_parent(&reply, &request), "{reply}");
}

#[test]
fn codex_gets_what_its_row_says() {
    let bench = Bench::start();
    let edit = |bench: &Bench, file: &str| {
        let mut edit = pascal(&bench.root, "PreToolUse");
        edit["tool_name"] = json!("apply_patch");
        edit["tool_input"] = json!({"command": format!(
            "*** Begin Patch\n*** Update File: {file}\n@@\n-a\n+b\n*** End Patch\n"
        )});
        edit
    };
    let start = bench.hook("codex", &pascal(&bench.root, "SessionStart"));
    if cfg!(unix) {
        let ctx = start
            .pointer(HOOK_CONTEXT)
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(!ctx.contains(SESSION), "{start}");
        assert!(!ctx.contains("branch advisory"), "{start}");
    } else {
        carries_rules(&start, HOOK_CONTEXT);
    }
    // The edit check runs before the patch is applied and lets it through with a live-hold note.
    bench.other_holds("src/held.rs");
    let noted = bench.hook("codex", &edit(&bench, "src/held.rs"));
    cannot_refuse(&noted);
    assert!(
        text(&noted, HOOK_CONTEXT).contains("src/held.rs"),
        "{noted}"
    );
    // Waiting is reported for an approval request and for the end of a turn.
    says_nothing(&bench.hook("codex", &pascal(&bench.root, "PermissionRequest")));
    says_nothing(&bench.hook("codex", &pascal(&bench.root, "Stop")));
    bench.hook("codex", &edit(&bench, "src/own.rs"));
    end_releases(&bench, "codex", &pascal(&bench.root, "SessionEnd"));

    // Messages from the Hub arrive at session start and at an edit as a non-blocking note.
    // No prompt hook is installed for Codex.
    let bench = Bench::start();
    let request = bench.request();
    let started = bench.hook("codex", &pascal(&bench.root, "SessionStart"));
    if cfg!(unix) {
        let ctx = started
            .pointer(HOOK_CONTEXT)
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            !ctx.contains(&request),
            "silent SessionStart must not carry dynamic requests: {started}"
        );
    } else {
        assert!(text(&started, HOOK_CONTEXT).contains(&request), "{started}");
    }
    let noted = bench.hook("codex", &edit(&bench, LED));
    cannot_refuse(&noted);
    assert!(text(&noted, HOOK_CONTEXT).contains(&request), "{noted}");
    // A call that names a subagent is handled as Claude Code's is. Whether Codex sends that
    // field was not checked, which is what the table says.
    let mut subagent = edit(&bench, LED);
    subagent["agent_id"] = json!("a1b2c3");
    let reply = bench.hook("codex", &subagent);
    assert!(under_parent(&reply, &request), "{reply}");
}

#[test]
fn cursor_gets_what_its_row_says() {
    let bench = Bench::start();
    let event = |bench: &Bench, name: &str| {
        json!({"hook_event_name": name, "conversation_id": SESSION, "session_id": SESSION,
            "workspace_roots": [bench.root]})
    };
    // An edit is checked before the write, where only a refusal can be said, and again just
    // after it, where the notes arrive.
    let tool = |bench: &Bench, name: &str, file: &str| {
        let mut edit = event(bench, name);
        edit["cwd"] = json!(bench.root);
        edit["tool_name"] = json!("Write");
        edit["tool_input"] = json!({"file_path": bench.file(file), "contents": "b"});
        edit
    };
    let edited = |bench: &Bench, file: &str| tool(bench, "postToolUse", file);
    carries_rules(
        &bench.hook("cursor", &event(&bench, "sessionStart")),
        "/additional_context",
    );
    // A live hold never refuses: before the write the answer is a bare allow, and the note is
    // kept for just after it.
    bench.other_holds("src/held.rs");
    let before = bench.hook("cursor", &tool(&bench, "preToolUse", "src/held.rs"));
    assert_eq!(before, json!({"permission": "allow"}));
    let noted = bench.hook("cursor", &edited(&bench, "src/held.rs"));
    assert!(
        text(&noted, "/additional_context").contains("src/held.rs"),
        "{noted}"
    );
    cannot_refuse(&noted);
    // Waiting is reported for the end of a turn only: Cursor reports no permission prompt. A
    // reply's text is kept on the machine until its turn ends; neither call says anything back.
    let mut replied = event(&bench, "afterAgentResponse");
    replied["text"] = json!("Shall I merge it?");
    says_nothing(&bench.hook("cursor", &replied));
    says_nothing(&bench.hook("cursor", &event(&bench, "stop")));
    bench.hook("cursor", &edited(&bench, "src/own.rs"));
    end_releases(&bench, "cursor", &event(&bench, "sessionEnd"));

    // Messages from the Hub arrive at session start and just after an edit, never holding it.
    let bench = Bench::start();
    let request = bench.request();
    let started = bench.hook("cursor", &event(&bench, "sessionStart"));
    assert!(
        text(&started, "/additional_context").contains(&request),
        "{started}"
    );
    // The allow before the write carries no text, so it does not spend the request's note.
    let before = bench.hook("cursor", &tool(&bench, "preToolUse", LED));
    assert_eq!(before, json!({"permission": "allow"}));
    let noted = bench.hook("cursor", &edited(&bench, LED));
    assert!(
        text(&noted, "/additional_context").contains(&request),
        "{noted}"
    );
    cannot_refuse(&noted);
    // An edit outside the session's Work is refused before the write, in exactly the fields
    // Cursor's permission schema documents.
    let refused = bench.hook("cursor", &tool(&bench, "preToolUse", "src/other.rs"));
    assert_eq!(refused["permission"], "deny", "{refused}");
    assert!(
        text(&refused, "/agent_message").contains("EDIT_UNLINKED"),
        "{refused}"
    );
    assert_eq!(refused["user_message"], refused["agent_message"]);
    assert_eq!(refused.as_object().unwrap().len(), 3, "{refused}");
    // The touch before the write records the file, so a note about a newly touched file (here,
    // Work another session just finished on it) is kept for just after the write.
    let bench = Bench::start();
    for (name, arguments) in [
        (
            "agentscm_start",
            json!({"task": "rework widgets", "paths": ["src/prior.rs"],
            "session": "other-session"}),
        ),
        (
            "agentscm_done",
            json!({"outcome": "complete", "summary": "done",
            "session": "other-session"}),
        ),
    ] {
        bench.tool(&bench.other, name, arguments);
    }
    let before = bench.hook("cursor", &tool(&bench, "preToolUse", "src/prior.rs"));
    assert_eq!(before, json!({"permission": "allow"}));
    let noted = bench.hook("cursor", &edited(&bench, "src/prior.rs"));
    assert!(
        text(&noted, "/additional_context").contains("may have changed src/prior.rs"),
        "{noted}"
    );
    // Subagents are not told apart: a call that names one is handled as the session's own.
    // Use a fresh request so the per-version edit-note dedupe does not suppress it.
    let bench = Bench::start();
    let request = bench.request();
    let mut subagent = edited(&bench, LED);
    subagent["agent_id"] = json!("a1b2c3");
    let reply = bench.hook("cursor", &subagent);
    assert!(
        text(&reply, "/additional_context").contains(&request),
        "{reply}"
    );
}

#[test]
fn github_copilot_gets_what_its_row_says() {
    // Copilot CLI's camelCase payloads, which name no event.
    let bench = Bench::start();
    let event = |bench: &Bench| json!({"sessionId": SESSION, "cwd": bench.root});
    let edit = |bench: &Bench, file: &str| {
        let mut edit = event(bench);
        edit["toolName"] = json!("edit");
        edit["toolArgs"] = json!({"path": bench.file(file), "old_str": "a", "new_str": "b"});
        edit
    };
    let mut start = event(&bench);
    start["source"] = json!("new");
    let started = bench.hook("copilot", &start);
    if cfg!(unix) {
        let ctx = started
            .pointer("/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(!ctx.contains(SESSION), "{started}");
        assert!(!ctx.contains("branch advisory"), "{started}");
    } else {
        carries_rules(&started, "/additionalContext");
    }
    // Copilot CLI's preToolUse has no non-denying note field, so a live hold lets the edit through
    // cleanly without refusing.
    bench.other_holds("src/held.rs");
    let reply = bench.hook("copilot", &edit(&bench, "src/held.rs"));
    cannot_refuse(&reply);
    // Waiting is reported for a permission prompt and for the end of a turn.
    let mut prompt = event(&bench);
    prompt["notification_type"] = json!("permission_prompt");
    says_nothing(&bench.hook("copilot", &prompt));
    let mut stop = event(&bench);
    stop["stopReason"] = json!("end_turn");
    says_nothing(&bench.hook("copilot", &stop));
    bench.hook("copilot", &edit(&bench, "src/own.rs"));
    let mut end = event(&bench);
    end["reason"] = json!("complete");
    end_releases(&bench, "copilot", &end);

    // Messages from the Hub arrive at session start. Before an edit Copilot CLI takes no note,
    // and a waiter's pending request never holds the holder's own edits.
    let bench = Bench::start();
    let request = bench.request();
    let mut start = event(&bench);
    start["source"] = json!("new");
    let started = bench.hook("copilot", &start);
    if cfg!(unix) {
        let ctx = started
            .pointer("/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            !ctx.contains(&request),
            "silent SessionStart must not carry dynamic requests: {started}"
        );
    } else {
        assert!(
            text(&started, "/additionalContext").contains(&request),
            "{started}"
        );
    }
    let checked = bench.hook("copilot", &edit(&bench, LED));
    cannot_refuse(&checked);
    says_nothing(&checked);
    // A call that names a subagent is put under its parent: its edit is not held for the
    // parent's request. Copilot CLI takes no note there, so the pointer to the lead is not shown.
    let mut subagent = edit(&bench, LED);
    subagent["agentId"] = json!("a1b2c3");
    says_nothing(&bench.hook("copilot", &subagent));
}

#[test]
fn gemini_cli_gets_what_its_row_says() {
    let bench = Bench::start();
    let edit = |bench: &Bench, file: &str| {
        let mut edit = pascal(&bench.root, "BeforeTool");
        edit["tool_name"] = json!("write_file");
        edit["tool_input"] = json!({"file_path": bench.file(file), "content": "b"});
        edit
    };
    carries_rules(
        &bench.hook("gemini", &pascal(&bench.root, "SessionStart")),
        HOOK_CONTEXT,
    );
    // The edit check runs before the write and lets edits through with a one-time live-hold note.
    bench.other_holds("src/held.rs");
    let noted = bench.hook("gemini", &edit(&bench, "src/held.rs"));
    cannot_refuse(&noted);
    assert!(
        text(&noted, "/systemMessage").contains("src/held.rs"),
        "{noted}"
    );
    // Waiting is reported for a tool permission prompt and for the end of a turn.
    let mut prompt = pascal(&bench.root, "Notification");
    prompt["notification_type"] = json!("ToolPermission");
    says_nothing(&bench.hook("gemini", &prompt));
    says_nothing(&bench.hook("gemini", &pascal(&bench.root, "AfterAgent")));
    bench.hook("gemini", &edit(&bench, "src/own.rs"));
    end_releases(&bench, "gemini", &pascal(&bench.root, "SessionEnd"));

    // Messages from the Hub arrive at session start, and before an edit as Gemini CLI's
    // `systemMessage`, which does not hold the edit.
    let bench = Bench::start();
    let request = bench.request();
    let started = bench.hook("gemini", &pascal(&bench.root, "SessionStart"));
    assert!(text(&started, HOOK_CONTEXT).contains(&request), "{started}");
    let status = bench.tool(
        &bench.own,
        "agentscm_work_status",
        json!({"session": SESSION}),
    );
    assert!(
        status.contains("hold-widget") && status.contains("; outcome "),
        "{status}"
    );
    assert!(!text(&started, HOOK_CONTEXT).contains("; outcome "));
    let noted = bench.hook("gemini", &edit(&bench, LED));
    assert!(text(&noted, "/systemMessage").contains(&request), "{noted}");
    assert!(noted.get("decision").is_none(), "{noted}");
    // Subagents are not told apart: a call that names one is handled as the session's own.
    // Use a fresh request so the per-version edit-note dedupe does not suppress it.
    let bench = Bench::start();
    let request = bench.request();
    let mut subagent = edit(&bench, LED);
    subagent["agent_id"] = json!("a1b2c3");
    let reply = bench.hook("gemini", &subagent);
    assert!(text(&reply, "/systemMessage").contains(&request), "{reply}");
}

#[test]
fn a_client_with_no_hooks_gets_what_its_row_says() {
    let bench = Bench::start();
    // The rules reach it in the MCP server's instructions, with no session ID: no hook ran.
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}}});
    let reply = bench.post("/mcp", &bench.own, &init);
    let instructions = text(&reply, "/result/instructions");
    assert!(
        agentscm::hub::agent_rules::carries_all(instructions),
        "{reply}"
    );
    assert!(
        !instructions.contains("AgentSCM native session ID"),
        "{reply}"
    );

    // Nothing is checked unless the agent asks: what it learns comes back in its own tool calls.
    bench.tool(
        &bench.other,
        "agentscm_start",
        json!({"task": "fix billing", "paths": ["src/billing.rs"]}),
    );
    let started = bench.tool(
        &bench.own,
        "agentscm_start",
        json!({"task": "refactor docs", "paths": ["docs/a.md"]}),
    );
    assert!(started.contains("fix billing"), "{started}");
    let checked = bench.tool(
        &bench.own,
        "agentscm_check",
        json!({"paths": ["docs/a.md"]}),
    );
    assert!(!checked.is_empty());

    // Its session end is reported only by its own `agentscm_done`: until then the other agent
    // is told of its task, and afterwards it is not.
    let seen = || bench.tool(&bench.other, "agentscm_status", json!({}));
    assert!(seen().contains("refactor docs"), "{}", seen());
    bench.tool(&bench.own, "agentscm_done", json!({}));
    assert!(!seen().contains("refactor docs"), "{}", seen());
}

/// What each agent set up from its table entry gets: its payloads are written from its vendor's
/// docs and source, not recorded from a live run. `note` is where it takes a note before a tool
/// call and `start` where it takes the session start context, when it takes one.
fn table_agent_gets_what_its_row_says(agent: &str, note: Option<&str>, start: Option<&str>) {
    let table = agentscm::clients::find(agent).unwrap().hooks.unwrap();
    let named = |kind| {
        table
            .events
            .iter()
            .find(|(_, event, _)| *event == kind)
            .map(|(name, ..)| *name)
            .unwrap()
    };
    use agentscm::clients::Event;
    // grok names its fields in camelCase; only `hook_event_name` is checked in its snake form.
    let sent = |payload: Value| {
        if !table.camel_case {
            return payload;
        }
        let camel = |key: &str| {
            let mut parts = key.split('_');
            let first = parts.next().unwrap_or_default().to_owned();
            parts.fold(first, |mut out, part| {
                out.push_str(&part[..1].to_ascii_uppercase());
                out.push_str(&part[1..]);
                out
            })
        };
        let object = payload.as_object().unwrap();
        Value::Object(
            object
                .iter()
                .map(|(key, value)| match key.as_str() {
                    "hook_event_name" => (key.clone(), value.clone()),
                    _ => (camel(key), value.clone()),
                })
                .collect(),
        )
    };
    // Junie names the session and folder only at its start.
    let payload = |bench: &Bench, kind| {
        let mut payload = pascal(&bench.root, named(kind));
        if table.session_at_start_only && kind != Event::Start {
            let object = payload.as_object_mut().unwrap();
            object.remove("session_id");
            object.remove("cwd");
        }
        payload
    };
    let edit = |bench: &Bench, file: &str| {
        let mut edit = payload(bench, Event::PreTool);
        edit["tool_name"] = json!(table.edit_tools[0]);
        edit["tool_input"] = json!({"file_path": bench.file(file), "content": "b"});
        sent(edit)
    };
    let payload = |bench: &Bench, kind| sent(payload(bench, kind));
    let bench = Bench::start();
    let started = bench.hook_in(agent, &payload(&bench, Event::Start), &bench.root);
    match start {
        Some(pointer) => carries_rules(&started, pointer),
        None => says_nothing(&started),
    }
    // The edit check runs before the write and lets live holds through with a note where the host
    // supports one, never refusing.
    bench.other_holds("src/held.rs");
    let reply = bench.hook_in(agent, &edit(&bench, "src/held.rs"), &bench.root);
    cannot_refuse(&reply);
    match note {
        Some(pointer) => assert!(text(&reply, pointer).contains("src/held.rs"), "{reply}"),
        None => says_nothing(&reply),
    }
    // Waiting is reported for the end of a turn and never answered.
    let mut stop = payload(&bench, Event::Stop);
    stop[if table.camel_case {
        "lastAssistantMessage"
    } else {
        "last_assistant_message"
    }] = json!("Done. Shall I push it?");
    says_nothing(&bench.hook_in(agent, &stop, &bench.root));
    bench.hook_in(agent, &edit(&bench, "src/own.rs"), &bench.root);
    // The end of the session releases what it held.
    assert!(bench.held_through(agent).contains(&"src/own.rs".to_owned()));
    bench.hook_in(agent, &payload(&bench, Event::End), &bench.root);
    let held = bench.held_through(agent);
    assert!(held.is_empty(), "{agent} still holds {held:?}");

    // Messages from the Hub arrive where the agent takes them, and never hold the edit.
    let bench = Bench::start();
    let request = bench.request();
    let started = bench.hook_in(agent, &payload(&bench, Event::Start), &bench.root);
    match start {
        Some(pointer) => assert!(text(&started, pointer).contains(&request), "{started}"),
        None => says_nothing(&started),
    }
    let noted = bench.hook_in(agent, &edit(&bench, LED), &bench.root);
    cannot_refuse(&noted);
    match note {
        Some(pointer) => assert!(text(&noted, pointer).contains(&request), "{noted}"),
        None => assert!(!noted.to_string().contains(&request), "{noted}"),
    }
}

#[test]
fn factory_droid_gets_what_its_row_says() {
    table_agent_gets_what_its_row_says("droid", None, (!cfg!(unix)).then_some(HOOK_CONTEXT));
}

#[test]
fn qwen_code_gets_what_its_row_says() {
    table_agent_gets_what_its_row_says("qwen", Some(HOOK_CONTEXT), Some(HOOK_CONTEXT));
}

#[test]
fn junie_cli_gets_what_its_row_says() {
    table_agent_gets_what_its_row_says("junie", Some("/additionalContext"), None);
}

#[test]
fn crush_gets_what_its_row_says() {
    table_agent_gets_what_its_row_says("crush", Some("/context"), None);
}

#[test]
fn grok_build_gets_what_its_row_says() {
    table_agent_gets_what_its_row_says("grok", Some(HOOK_CONTEXT), None);
}

/// grok also runs Claude Code's and Cursor's hook files; those hooks leave the session to grok's.
#[test]
fn hooks_of_other_agents_say_nothing_when_grok_runs_them() {
    let bench = Bench::start();
    bench.other_holds("src/held.rs");
    let file = bench.file("src/held.rs");
    let mut claude = pascal(&bench.root, "PreToolUse");
    claude["tool_name"] = json!("Edit");
    claude["tool_input"] = json!({"file_path": file, "old_string": "a"});
    // Cursor's check after the write.
    let cursor = json!({"hook_event_name": "postToolUse", "conversation_id": SESSION,
        "session_id": SESSION, "workspace_roots": [bench.root], "cwd": bench.root,
        "tool_name": "Write", "tool_input": {"file_path": file, "contents": "b"}});
    let env = [("GROK_HOOK_EVENT", "pre_tool_use")];
    says_nothing(&bench.hook_env("claude", &claude, &bench.root, &env));
    says_nothing(&bench.hook_env("cursor", &cursor, &bench.root, &env));
    assert!(bench.held_through("claude").is_empty());
    assert!(bench.held_through("cursor").is_empty());
    // grok's own hook, run as grok runs it, still answers.
    let own = json!({"hookEventName": "pre_tool_use", "hook_event_name": "PreToolUse",
        "sessionId": SESSION, "session_id": SESSION, "cwd": bench.root,
        "toolName": "write", "toolInput": {"file_path": file, "content": "b"}});
    let reply = bench.hook_env("grok", &own, &bench.root, &env);
    assert!(
        text(&reply, HOOK_CONTEXT).contains("src/held.rs"),
        "{reply}"
    );
}

/// Antigravity's camelCase payloads, written from its hooks documentation: rules arrive at the
/// session start as an injected step, and before a tool call it takes no note. It has no session
/// end event, so its holds lapse on their own.
#[test]
fn antigravity_gets_what_its_row_says() {
    let payload = |bench: &Bench, event: &str| {
        json!({"hookEventName": event, "conversationId": SESSION, "cwd": bench.root,
            "workspacePaths": [bench.root], "lastUserInput": "private"})
    };
    let edit = |bench: &Bench, file: &str| {
        let mut edit = payload(bench, "PreToolUse");
        edit["toolCall"] = json!({"id": "1", "name": "write_file",
            "args": {"Path": bench.file(file), "Content": "b"}});
        edit
    };
    const STEP: &str = "/injectSteps/0/systemMessage/systemMessage";
    let bench = Bench::start();
    let started = bench.hook_in("antigravity", &payload(&bench, "SessionStart"), &bench.root);
    if cfg!(unix) {
        let ctx = started
            .pointer(STEP)
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(!ctx.contains(SESSION), "{started}");
        assert!(!ctx.contains("branch advisory"), "{started}");
    } else {
        carries_rules(&started, STEP);
    }
    bench.other_holds("src/held.rs");
    // Its tool hook must always decide; `allow` hands the call to its own permission policy.
    let reply = bench.hook_in("antigravity", &edit(&bench, "src/held.rs"), &bench.root);
    assert_eq!(reply, json!({"decision": "allow"}));
    says_nothing(&bench.hook_in("antigravity", &payload(&bench, "Stop"), &bench.root));
    bench.hook_in("antigravity", &edit(&bench, "src/own.rs"), &bench.root);
    assert!(
        bench
            .held_through("antigravity")
            .contains(&"src/own.rs".to_owned())
    );

    // A Hub message arrives at the session start, and is not shown before an edit.
    let bench = Bench::start();
    let request = bench.request();
    let started = bench.hook_in("antigravity", &payload(&bench, "SessionStart"), &bench.root);
    if cfg!(unix) {
        let ctx = started
            .pointer(STEP)
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            !ctx.contains(&request),
            "silent SessionStart must not carry dynamic requests: {started}"
        );
    } else {
        assert!(text(&started, STEP).contains(&request), "{started}");
    }
    let noted = bench.hook_in("antigravity", &edit(&bench, LED), &bench.root);
    assert_eq!(noted["decision"], "allow", "{noted}");
    assert!(!noted.to_string().contains(&request), "{noted}");
}
