//! `agentscm demo`: three simulated agents, a throwaway in-process hub and the hub's real hook
//! endpoint, using file names from the Git repository it runs in (sample names outside one, kept in
//! its temporary directory). The repository is only read,
//! with `git rev-parse`, `git remote get-url`, `git log` and `git ls-files`; everything the hub
//! stores lives in a private temporary directory that is removed after the hub has stopped, on a
//! normal exit, Ctrl-C, SIGTERM or SIGHUP (not on SIGKILL).
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentscm::backend::LocalBackend;
use agentscm::hub::session::never_hold;
use agentscm::hub::store::{
    self, ForgeIdentity, Store, mint_bound_agent_token, mint_web_read_token, validate_repository,
};
use agentscm::hub::{HubState, local_page, router_with};
use agentscm::team::auth::generate_secret;
use agentscm::{Error, Result};
use clap::Args;
use reqwest::Client;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::hub_cli::{clean, map_hub_error, open_url};

const NOT_A_REPOSITORY: &str = "not a Git repository";
const NOT_ENOUGH_FILES: &str = "fewer than two tracked files the hub can hold";
/// File names the agents use when the demo runs outside a usable Git repository.
const SAMPLE_FILES: [&str; 3] = ["src/errors.rs", "src/handlers.rs", "src/parser.rs"];
/// The longest path the hub accepts as a file key.
const MAX_PATH_BYTES: usize = 1024;
/// How long the hub gets to stop before its task is aborted.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// The forge repository id every demo token is bound to; the status page scopes by it.
const REPOSITORY_ID: i64 = 1;
const TOKEN_TTL_SECONDS: i64 = 7 * 24 * 3600;
/// The local page link's read-only token lives no longer than `hub page`'s.
const PAGE_TTL_SECONDS: i64 = 12 * 3600;
const HEARTBEAT: Duration = Duration::from_secs(60);
/// Heartbeats between session renewals: 25 minutes, inside the hub's 30-minute hold cap.
const RENEW_EVERY: u32 = 25;
const HISTORY_COMMITS: &str = "400";
/// Printed last. Names both forms: installs without Node have no `npx`, and `npx` puts no `agentscm` on `PATH`.
const NEXT_STEP: &str = "To set it up for real, run agentscm quickstart (or npx agentscm): guided setup that tells you what it will change before it does.";

#[derive(Debug, Args)]
pub struct DemoArgs {
    /// Print the local page's link without opening a browser.
    #[arg(long)]
    no_open: bool,
    /// Run the scripted steps, print, and exit.
    #[arg(long, hide = true)]
    once: bool,
}

/// Removes the temporary directory when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn create() -> Result<Self> {
        let suffix = generate_secret().map_err(|_| Error::Invalid("random source".into()))?;
        let path = std::env::temp_dir().join(format!("agentscm-demo-{}", &suffix.expose()[..12]));
        #[cfg_attr(not(unix), allow(unused_mut))] // only unix sets a mode
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Agent {
    user: &'static str,
    tool: &'static str,
    /// The hook endpoint: `claude` or `codex`.
    hook: &'static str,
    /// The session id prefix; a rotation appends a counter.
    session_prefix: &'static str,
    session: String,
    secret: String,
    task: String,
    /// The files it edits; replayed when its session is renewed.
    files: Vec<String>,
    /// The files its Work declares: its own, and any it will ask to have handed over.
    scope: Vec<String>,
    /// Its Work, once declared.
    work: Option<String>,
}

enum Event<'a> {
    Start,
    Edit(&'a str),
    End,
}

impl Agent {
    fn rotate(&mut self, round: u32) {
        self.session = format!("{}-{round}", self.session_prefix);
    }
}

/// The throwaway hub: serves on a loopback port until `stop`.
struct Server {
    base: String,
    store: Arc<dyn Store>,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

impl Server {
    async fn start(dir: &Path) -> Result<Self> {
        let store = store::open(&format!("sqlite://{}", dir.join("hub.sqlite").display()))
            .map_err(map_hub_error)?;
        let objects = LocalBackend::open(dir.join("objects"))?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let bind = listener.local_addr()?;
        let base = format!("http://{bind}");
        let state = HubState::new(store.clone(), Arc::new(objects)).with_demo();
        let app = router_with(state, local_page::routes_for(bind, false));
        let (shutdown, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            agentscm::http_listener::serve(listener, app, async {
                let _ = stopped.await;
            })
            .await;
            Ok(())
        });
        Ok(Self {
            base,
            store,
            shutdown,
            task,
        })
    }

    /// A token for a synthetic user; every one is bound to the same repository id.
    fn mint(
        &self,
        id: i64,
        login: &str,
        name: &str,
        repository: &str,
        read_only: bool,
    ) -> Result<String> {
        let identity = ForgeIdentity {
            provider: "github".into(),
            host: "github.com".into(),
            user_id: id,
        };
        let user = self
            .store
            .upsert_user(&identity, login)
            .map_err(map_hub_error)?;
        let token = mint_bound_agent_token(
            &*self.store,
            &user.id,
            name,
            repository,
            REPOSITORY_ID,
            TOKEN_TTL_SECONDS,
            read_only,
        );
        Ok(token.map_err(map_hub_error)?.1.expose().to_owned())
    }

    /// A read-only link to the local page, owned by the first demo user.
    fn page_link(&self, repository: &str) -> Result<String> {
        let identity = ForgeIdentity {
            provider: "github".into(),
            host: "github.com".into(),
            user_id: 1,
        };
        let owner = self
            .store
            .upsert_user(&identity, "demo-alex")
            .map_err(map_hub_error)?;
        // Bound to the same repository id as the agents' tokens, so it reads their Work.
        let (_, secret, _) = mint_web_read_token(
            &*self.store,
            &owner.id,
            repository,
            REPOSITORY_ID,
            PAGE_TTL_SECONDS,
        )
        .map_err(map_hub_error)?;
        Ok(format!("{}/local/#token={}", self.base, secret.expose()))
    }

    /// Stops serving and waits (briefly) for the hub to let go of its database file.
    async fn stop(mut self) {
        let _ = self.shutdown.send(());
        if tokio::time::timeout(STOP_GRACE, &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            let _ = self.task.await;
        }
    }
}

struct Driver {
    client: Client,
    base: String,
    root: String,
    /// Round trips of the scripted steps; `None` once they are done.
    latencies: Option<Vec<Duration>>,
}

impl Driver {
    /// A session start, then its edits.
    async fn begin(&mut self, agent: &mut Agent) -> Result<()> {
        self.hook(agent, Event::Start).await?;
        self.declare(agent).await?;
        for file in &agent.files {
            self.hook(agent, Event::Edit(file)).await?;
        }
        Ok(())
    }

    /// Declared Work gives the hub the task it quotes in a note, and the local page its lanes.
    async fn declare(&mut self, agent: &mut Agent) -> Result<()> {
        if agent.scope.is_empty() || agent.work.is_some() {
            return Ok(());
        }
        let start = json!({"task": agent.task, "paths": agent.scope, "session": agent.session,
            "issue_choice": {"kind": "not_provided"}});
        let started = self.call(agent, "agentscm_start", start).await?;
        agent.work = started
            .pointer("/structuredContent/work/item/id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(())
    }

    /// Records a checkpoint of `kind` on the agent's Work, at its current sequence.
    async fn checkpoint(&self, agent: &Agent, kind: &str, summary: &str) -> Result<()> {
        let Some(work) = &agent.work else {
            return Err(Error::Invalid(format!("{} declared no Work", agent.user)));
        };
        let intent = self
            .call(
                agent,
                "agentscm_work_intent",
                json!({"work_id": work, "session": agent.session}),
            )
            .await?;
        let field = |name: &str| {
            intent
                .pointer(&format!("/structuredContent/{name}"))
                .cloned()
        };
        let checkpoint = json!({"work_id": work, "session": agent.session, "kind": kind,
            "summary": summary, "operation_id": format!("{}-{kind}", agent.session),
            "generation": field("generation"), "expected_updated_seq": field("updated_seq")});
        self.call(agent, "agentscm_work_checkpoint", checkpoint)
            .await?;
        Ok(())
    }

    /// One real hook call; returns the hub's JSON answer.
    async fn hook(&mut self, agent: &Agent, event: Event<'_>) -> Result<Value> {
        let mut body = json!({"session_id": agent.session, "cwd": self.root});
        match event {
            Event::Start => body["hook_event_name"] = json!("SessionStart"),
            Event::End => body["hook_event_name"] = json!("SessionEnd"),
            Event::Edit(file) => {
                body["hook_event_name"] = json!("PreToolUse");
                if agent.hook == "codex" {
                    body["tool_name"] = json!("apply_patch");
                    body["tool_input"] = json!({"command": format!(
                        "*** Begin Patch\n*** Update File: {file}\n@@\n+demo\n*** End Patch\n")});
                } else {
                    body["tool_name"] = json!("Edit");
                    body["tool_input"] = json!({"file_path": format!("{}/{file}", self.root)});
                }
            }
        }
        let started = Instant::now();
        let reply = self
            .client
            .post(format!("{}/v1/hub/hook/{}", self.base, agent.hook))
            .bearer_auth(&agent.secret)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|error| Error::Invalid(format!("demo hub call failed: {error}")))?;
        let status = reply.status();
        let text = reply.text().await.unwrap_or_default();
        if let Some(latencies) = &mut self.latencies {
            latencies.push(started.elapsed());
        }
        if !status.is_success() {
            return Err(Error::Invalid(format!("demo hub answered {status}")));
        }
        Ok(serde_json::from_str(&text)?)
    }

    /// One real MCP tool call; returns the result text, and fails when the tool reports an error.
    async fn tool(&self, agent: &Agent, name: &str, arguments: Value) -> Result<String> {
        let result = self.call(agent, name, arguments).await?;
        Ok(result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned())
    }

    /// One real MCP tool call; returns its whole result, and fails when the tool reports an error.
    async fn call(&self, agent: &Agent, name: &str, arguments: Value) -> Result<Value> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        let reply = self
            .client
            .post(format!("{}/mcp", self.base))
            .bearer_auth(&agent.secret)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|error| Error::Invalid(format!("demo hub call failed: {error}")))?;
        let status = reply.status();
        let reply: Value = serde_json::from_str(&reply.text().await.unwrap_or_default())?;
        let result = &reply["result"];
        match result.pointer("/content/0/text").and_then(Value::as_str) {
            Some(_) if status.is_success() && result["isError"] != json!(true) => {
                Ok(result.clone())
            }
            _ => Err(Error::Invalid(format!(
                "the demo hub's {name} failed ({status}): {reply}"
            ))),
        }
    }

    /// Experimental handoff: `asker` explicitly asks `holder` for `file`, `holder` hands it over,
    /// and `asker`'s edit passes cleanly.
    async fn handoff(&mut self, holder: &Agent, asker: &Agent, file: &str) -> Result<()> {
        let asked = json!({"path": file, "session": asker.session});
        let ask_text = self.tool(asker, "agentscm_ask", asked).await?;
        if !ask_text.starts_with("AgentSCM: asked ") {
            return Err(Error::Invalid(format!(
                "unexpected agentscm_ask reply: {ask_text}"
            )));
        }
        let handed = json!({"path": file, "accept": true, "session": holder.session});
        let text = self.tool(holder, "agentscm_handoff", handed).await?;
        if !text.starts_with("AgentSCM: handed ") {
            return Err(Error::Invalid(format!(
                "unexpected agentscm_handoff reply: {text}"
            )));
        }
        let edit = self.hook(asker, Event::Edit(file)).await?;
        if is_denied(&edit) {
            return Err(Error::Invalid(format!(
                "the demo hub refused the edit after a handoff: {edit}"
            )));
        }
        Ok(())
    }
}

pub async fn run(args: DemoArgs) -> Result<()> {
    // Registered first, so a signal during setup is held until the cleanup below.
    let stop = stop_signal()?;
    let dir = TempDir::create()?;
    let here = git(Path::new("."), &["rev-parse", "--show-toplevel"])
        .map(|out| out.trim().to_owned())
        .ok()
        .filter(|root| !root.is_empty());
    // Outside a Git repository, or in one with too few files, the agents use sample names.
    let (root, files, repository, sampled) = match here.map(|root| (pick_files(&root), root)) {
        Some((Ok(files), root)) => {
            let repository = repository_name(&root);
            (root, files, repository, false)
        }
        _ => {
            let (root, files) = sample(&dir.0)?;
            (root, files, SAMPLE_REPOSITORY.to_owned(), true)
        }
    };
    let server = Server::start(&dir.0).await?;
    let result = tokio::select! {
        biased;
        () = stop => Ok(()),
        result = scenario(&args, &server, &root, &repository, &files, sampled) => result,
    };
    // The hub must release its database before the directory goes.
    server.stop().await;
    drop(dir);
    result
}

/// Resolves on Ctrl-C, and on unix on SIGTERM or SIGHUP. The handlers exist when this returns.
fn stop_signal() -> Result<impl Future<Output = ()>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        Ok(async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
                _ = hangup.recv() => {}
            }
        })
    }
    #[cfg(not(unix))]
    {
        let mut interrupt = tokio::signal::windows::ctrl_c()?;
        Ok(async move {
            interrupt.recv().await;
        })
    }
}

async fn scenario(
    args: &DemoArgs,
    server: &Server,
    root: &str,
    repository: &str,
    files: &[String],
    sampled: bool,
) -> Result<()> {
    let base = server.base.clone();
    let mint = |id, login, name, read_only| server.mint(id, login, name, repository, read_only);
    let name = |file: &str| file.rsplit('/').next().unwrap_or(file).to_owned();
    // With only two files the third agent takes the last one and the first agent just one.
    let last = files.len().min(3) - 1;
    let (alex_files, riley_file) = (&files[..last], &files[last]);
    let agent = |id, user, tool, hook, prefix, task: String, files: &[String]| -> Result<Agent> {
        // Named by its hook (claude, codex): the local page maps those to agent names and marks.
        let secret = mint(id, user, hook, false)?;
        Ok(Agent {
            user,
            tool,
            hook,
            session_prefix: prefix,
            session: prefix.to_owned(),
            secret,
            task,
            files: files.to_vec(),
            scope: files.to_vec(),
            work: None,
        })
    };
    let mut alex = agent(
        1,
        "demo-alex",
        "claude-code",
        "claude",
        "demo-a",
        format!("Refactor error handling in {}", name(&files[0])),
        alex_files,
    )?;
    // The refused agent has no files to replay: its one edit is the contested one.
    let mut sam = agent(
        2,
        "demo-sam",
        "claude-code",
        "claude",
        "demo-b",
        format!("Update docs for {}", name(&files[0])),
        &[],
    )?;
    let mut riley = agent(
        3,
        "demo-riley",
        "codex",
        "codex",
        "demo-c",
        format!("Add tests for {}", name(riley_file)),
        std::slice::from_ref(riley_file),
    )?;

    // Needs a file alex holds that riley does not: with two files, files[1] is riley's own.
    let handoff = files.len() > 2;
    if handoff {
        riley.scope.push(files[1].clone());
    }

    let mut driver = Driver {
        client: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|error| Error::Invalid(error.to_string()))?,
        base: base.clone(),
        root: root.to_owned(),
        latencies: Some(Vec::new()),
    };
    driver.begin(&mut alex).await?;
    driver
        .checkpoint(
            &alex,
            "decision",
            "Keep one error type for the crate; handlers convert at the edge.",
        )
        .await?;
    driver.begin(&mut riley).await?;
    driver.hook(&sam, Event::Start).await?;
    let first_edit = driver.hook(&sam, Event::Edit(&files[0])).await?;
    if is_denied(&first_edit) {
        return Err(Error::Invalid(format!(
            "the demo hub refused an edit to a held file: {first_edit}"
        )));
    }
    let note = first_edit
        .pointer("/hookSpecificOutput/additionalContext")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::Invalid(format!(
                "the demo hub did not return a live-hold note: {first_edit}"
            ))
        })?;
    let repeat = driver.hook(&sam, Event::Edit(&files[0])).await?;
    if is_denied(&repeat) {
        return Err(Error::Invalid(format!(
            "the demo hub refused a repeat: {repeat}"
        )));
    }
    // Sam declares its docs task only now, so its first edit above carried the note, and finishes it.
    sam.scope = vec![files[0].clone()];
    driver.declare(&mut sam).await?;
    let done = json!({"outcome": "complete", "session": sam.session,
        "summary": format!("Docs for {} follow {}'s error handling.", name(&files[0]), alex.user)});
    driver.tool(&sam, "agentscm_done", done).await?;
    sam.scope.clear();
    if handoff {
        driver.handoff(&alex, &riley, &files[1]).await?;
        // Renewal replays the new holds: riley holds files[1] now, alex no longer.
        alex.files.retain(|file| *file != files[1]);
        riley.files.push(files[1].clone());
        let decision = format!(
            "Test {} with the parser, so took it over from {}.",
            name(&files[1]),
            alex.user
        );
        driver.checkpoint(&riley, "decision", &decision).await?;
    }
    let health = match driver
        .client
        .get(format!("{base}/v1/hub/health"))
        .send()
        .await
    {
        Ok(reply) => reply.text().await.unwrap_or_default(),
        Err(error) => return Err(Error::Invalid(format!("demo hub health failed: {error}"))),
    };
    let health: Value = serde_json::from_str(&health).unwrap_or(Value::Null);
    let mut latencies = driver.latencies.take().unwrap_or_default();

    if sampled {
        println!(
            "Simulated agents, real hub, sample file names (run it inside a Git repository to use yours)."
        );
    } else {
        println!("Simulated agents, real hub, your file names.");
        println!("Repository: {}", clean(repository));
    }
    println!("Hub: {base} (throwaway, this process only)");
    println!(
        "1. {} ({}) starts \"{}\" and edits {}.",
        alex.user,
        alex.tool,
        alex.task,
        alex_files.join(" and ")
    );
    println!(
        "2. {} ({}) starts \"{}\" and edits {riley_file}; no conflict.",
        riley.user, riley.tool, riley.task
    );
    println!(
        "3. {} ({}) starts \"{}\" and edits {}. The hub lets it through with a one-time note:",
        sam.user, sam.tool, sam.task, files[0]
    );
    // The hub separates its lines with newlines; `clean` alone would run them together.
    for line in note.lines().filter(|line| !line.trim().is_empty()) {
        println!("     {}", clean(line));
    }
    println!(
        "4. {} edits the same file again. Already noted: silent, let through.",
        sam.user
    );
    if handoff {
        println!(
            "5. {} ({}) asks {}'s agent to hand over {} (experimental), and {} hands it over; {}'s edit passes.",
            riley.user, riley.tool, alex.user, files[1], alex.user, riley.user
        );
    }
    println!("{}", latency_line(&mut latencies, &health));
    if args.once {
        println!("Done; nothing was written to your repository.");
        println!("{NEXT_STEP}");
        return Ok(());
    }
    let link = server.page_link(repository)?;
    println!("Local page: {link}");
    println!("It shows each agent's task, the files they share and what they decided.");
    if !args.no_open && can_open_browser() {
        open_url(&link);
    }
    println!("Press Ctrl-C to stop; nothing was written to your repository.");
    println!("{NEXT_STEP}");

    // The hub caps a hold at 30 minutes, so every 25 minutes each agent ends its session and
    // starts a fresh one that replays its edits; the refused agent has none to replay.
    let mut tick = tokio::time::interval(HEARTBEAT);
    // After a sleep, carry on from now instead of firing every missed beat at once.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    let mut agents = [&mut alex, &mut riley, &mut sam];
    // Runs until `run` drops this future on a stop signal.
    for beat in 1_u32.. {
        tick.tick().await;
        if server.task.is_finished() {
            return Err(Error::Invalid("the demo hub stopped".into()));
        }
        if beat % RENEW_EVERY == 0 {
            // Two passes: no new hold can be refused because an old one is still live.
            for agent in agents.iter() {
                let _ = driver.hook(agent, Event::End).await;
            }
            for agent in agents.iter_mut() {
                agent.rotate(beat);
                let _ = driver.begin(agent).await;
            }
            continue;
        }
        for agent in agents.iter() {
            let _ = match agent.files.first() {
                Some(file) => driver.hook(agent, Event::Edit(file)).await,
                None => driver.hook(agent, Event::Start).await,
            };
        }
    }
    Ok(())
}

/// Whether a browser can open here: always on macOS and Windows, with a display on Linux.
fn can_open_browser() -> bool {
    cfg!(any(target_os = "macos", windows))
        || ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// Whether the hub refused the edit, in Claude Code's hook output format.
fn is_denied(reply: &Value) -> bool {
    reply.pointer("/hookSpecificOutput/permissionDecision") == Some(&json!("deny"))
}

fn latency_line(latencies: &mut [Duration], health: &Value) -> String {
    latencies.sort_unstable();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let counter = |name: &str| health["coordination"][name].as_u64().unwrap_or(0);
    format!(
        "Hook latency: {:.1} ms median ({:.1}-{:.1} ms over {} calls); hub counted {} refused, {} repeated, p95 {} ms",
        ms(latencies[latencies.len() / 2]),
        ms(latencies[0]),
        ms(latencies[latencies.len() - 1]),
        latencies.len(),
        counter("denied"),
        counter("repeated"),
        counter("hook_p95_ms"),
    )
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.quotepath=off", "-c", "core.fsmonitor=false"])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(std::process::Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(Error::Invalid(NOT_A_REPOSITORY.into()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Tracked files the hub would hold, most often changed in recent history first, then the rest
/// in `git ls-files` order. At least two.
fn pick_files(root: &str) -> Result<Vec<String>> {
    let usable = |path: &str| {
        !never_hold(path)
            && path.len() <= MAX_PATH_BYTES
            && !path
                .chars()
                .any(|c| c.is_control() || matches!(c, '"' | '\\' | '*' | '\u{FFFD}'))
    };
    // `<mode> <object> <stage>\t<path>`; mode 160000 is a submodule, not a file.
    let staged = git(Path::new(root), &["ls-files", "--stage"])?;
    let mut tracked: Vec<&str> = staged
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(info, path)| !info.starts_with("160000 ") && usable(path))
        .map(|(_, path)| path)
        .collect();
    // A conflicted file is listed once per merge stage; the list is sorted by path.
    tracked.dedup();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let history = git(
        Path::new(root),
        &["log", "--name-only", "--format=", "-n", HISTORY_COMMITS],
    )
    .unwrap_or_default();
    for path in history.lines() {
        *counts.entry(path).or_default() += 1;
    }
    // Stable sort: ties and unchanged files keep ls-files order.
    let mut files = tracked;
    files.sort_by_key(|path| std::cmp::Reverse(counts.get(path).copied().unwrap_or(0)));
    if files.len() < 2 {
        return Err(Error::Invalid(NOT_ENOUGH_FILES.into()));
    }
    Ok(files.into_iter().take(3).map(str::to_owned).collect())
}

const SAMPLE_REPOSITORY: &str = "local/sample";

/// Sample files in the demo's own temporary directory, for a run outside a usable repository.
fn sample(dir: &Path) -> Result<(String, Vec<String>)> {
    let root = dir.join("sample");
    std::fs::create_dir_all(root.join("src"))?;
    for file in SAMPLE_FILES {
        std::fs::write(root.join(file), "")?;
    }
    let files = SAMPLE_FILES.iter().map(|file| (*file).to_owned()).collect();
    Ok((root.display().to_string(), files))
}

/// `owner/name` from the origin remote when it validates, else `local/<directory>`.
fn repository_name(root: &str) -> String {
    let remote = git(Path::new(root), &["remote", "get-url", "origin"]).unwrap_or_default();
    let remote = remote.trim().trim_end_matches('/');
    let remote = remote.strip_suffix(".git").unwrap_or(remote);
    let mut parts = remote.rsplit(['/', ':']);
    if let (Some(name), Some(owner)) = (parts.next(), parts.next())
        && validate_repository(&format!("{owner}/{name}")).is_ok()
    {
        return format!("{owner}/{name}");
    }
    let directory: String = Path::new(root)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let directory = directory.trim_matches('.');
    format!(
        "local/{}",
        if directory.is_empty() {
            "repository"
        } else {
            directory
        }
    )
}
