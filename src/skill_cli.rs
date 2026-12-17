//! `agentscm skill`: browse and adopt the embedded supported skills, report adoption to the Hub,
//! read a branch's run, record self-reported evidence and enforce the Stop gate.

use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::Duration;

use agentscm::forge::encode_path_segment;
use agentscm::git_collisions::{
    StaleBaseCheckRequest, StaleBaseVerdict, stale_base_gate_enabled, stale_base_stop_check,
};
use agentscm::hub::forge_http;
use agentscm::skill_workflow::supported::{
    self, AdoptionStatus, Assurance, CatalogEntry, Detail, Evidence, EvidenceKind, GateState,
    LOCK_PATH, LocalBundle, LocalSkill, Params, RunView, SkillLock, SkillPin,
};
use agentscm::{Error, Result};
use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::agent_stop::{self, Prepared, StopAgent, StopInput};
use crate::client_config;

const REPLY_BYTES: usize = 1024 * 1024;
const HUB_TIMEOUT: Duration = Duration::from_secs(5);
/// The whole Stop decision, which can make two Hub calls. The installed hook's limit
/// (`client_plugin::SKILL_STOP_LIMIT`) is above this, so a Hub outage allows the stop in time.
pub const STOP_BUDGET: Duration = Duration::from_secs(4);
const DEFAULT_SKILL: &str = "pr-gate";
const MAX_REASON: usize = 2000;

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum AgentArg {
    Claude,
    Codex,
    Cursor,
}

#[derive(Debug, Subcommand)]
pub enum SkillCommand {
    /// List the supported skills in this binary and which ones this repository adopted.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show one supported skill in full, including its gates.
    Show {
        name: String,
        #[arg(long)]
        version: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Adopt a skill (or change its version or parameters) in the repository lock file.
    Add {
        name: String,
        #[arg(long)]
        version: Option<u32>,
        /// Pin a skill defined in this repository: the path of its `skill.json` manifest,
        /// relative to the repository root. Its procedure is the manifest's entrypoint.
        #[arg(long, conflicts_with = "version")]
        path: Option<String>,
        /// `key=value`; `key=null` resets the parameter to its default. Repeatable.
        #[arg(long = "param")]
        params: Vec<String>,
    },
    /// Remove a skill from the repository lock file.
    Remove { name: String },
    /// Send this checkout's lock file to the Hub as the repository's adoption.
    ReportAdoption,
    /// Show where a branch stands in its skill run, as the Hub sees it.
    Status {
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Record self-reported evidence for a gate at the current HEAD.
    Evidence {
        #[arg(long)]
        gate: String,
        #[arg(long)]
        kind: String,
        #[arg(long)]
        summary: String,
        #[arg(long)]
        url: Option<String>,
        #[arg(long = "pr")]
        pull_request: Option<u64>,
        #[arg(long, default_value = DEFAULT_SKILL)]
        skill: String,
        /// JSON file with the evidence detail (command, exit_code, findings, resolved, ...).
        #[arg(long)]
        detail_json: Option<PathBuf>,
        #[arg(long)]
        branch: Option<String>,
        /// Your native session ID. A reviewer passes it so its own Stop hook does not hold it at
        /// the author's step.
        #[arg(long)]
        session: Option<String>,
    },
    /// Stop-hook mode: read the hook JSON on standard input and block while a gate needs the agent.
    Stop {
        #[arg(long, value_enum, required_unless_present = "release")]
        agent: Option<AgentArg>,
        /// Release the stop hook for this branch's current HEAD (explicit owner deferral, without recording evidence).
        #[arg(long)]
        release: bool,
        /// Branch to release when using `--release` (defaults to the current branch).
        #[arg(long, requires = "release")]
        branch: Option<String>,
        /// Optional note recorded locally with `--release`.
        #[arg(long, requires = "release")]
        reason: Option<String>,
    },
}

pub async fn run(data_dir: &Path, command: SkillCommand) -> Result<()> {
    match command {
        SkillCommand::List { json } => list(json),
        SkillCommand::Show {
            name,
            version,
            json,
        } => show(&name, version, json),
        SkillCommand::Add {
            name,
            version,
            path,
            params,
        } => match path {
            Some(path) => add_local(&name, &path, &params),
            None => add(&name, version, &params),
        },
        SkillCommand::Remove { name } => remove(&name),
        SkillCommand::ReportAdoption => report_adoption().await,
        SkillCommand::Status { branch, json } => status(branch, json).await,
        SkillCommand::Evidence {
            gate,
            kind,
            summary,
            url,
            pull_request,
            skill,
            detail_json,
            branch,
            session,
        } => {
            let args = EvidenceArgs {
                gate,
                kind,
                summary,
                url,
                pull_request,
                skill,
                detail_json,
                branch,
                session,
            };
            record(args).await
        }
        SkillCommand::Stop {
            agent,
            release,
            branch,
            reason,
        } => {
            if release {
                return release_stop(branch, reason);
            }
            let agent = match agent.ok_or_else(|| invalid("--agent is required"))? {
                AgentArg::Claude => StopAgent::Claude,
                AgentArg::Codex => StopAgent::Codex,
                AgentArg::Cursor => StopAgent::Cursor,
            };
            println!("{}", stop(data_dir, agent, std::io::stdin()).await);
            Ok(())
        }
    }
}

// ---- git and repository ----------------------------------------------------------------

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Process::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn repo_root(dir: &Path) -> Result<PathBuf> {
    git(dir, &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .ok_or_else(|| invalid("not inside a Git repository"))
}

fn cwd() -> Result<PathBuf> {
    Ok(std::env::current_dir()?)
}

fn current_branch(dir: &Path) -> Option<String> {
    git(dir, &["symbolic-ref", "--short", "-q", "HEAD"]).filter(|b| !b.is_empty())
}

fn default_branch(dir: &Path) -> String {
    git(
        dir,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .and_then(|r| r.strip_prefix("origin/").map(str::to_owned))
    .unwrap_or_else(|| "main".into())
}

/// Commits on HEAD that the default branch lacks; `None` when neither ref resolves.
fn commits_ahead(dir: &Path, default: &str) -> Option<u64> {
    [
        format!("origin/{default}..HEAD"),
        format!("{default}..HEAD"),
    ]
    .iter()
    .find_map(|range| git(dir, &["rev-list", "--count", range])?.parse().ok())
}

fn read_lock(root: &Path) -> Result<Option<SkillLock>> {
    match std::fs::read(root.join(LOCK_PATH)) {
        Ok(bytes) => SkillLock::parse(&bytes).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// One repository skill's bytes from the checkout: the manifest at `path` and the procedure
/// its entrypoint names, each a regular file (not a symlink, device or pipe) of at most 64 KiB.
fn read_bundle(root: &Path, path: &str) -> Result<LocalBundle> {
    let read = |rel: &str| -> Result<String> {
        agentscm::store::validate_path(rel)?;
        let file = root.join(rel);
        let meta = std::fs::symlink_metadata(&file)?;
        // A symlink anywhere on the path (the file or a parent directory) could lead outside
        // the repository; the resolved path must be the literal one.
        if !meta.file_type().is_file() || file.canonicalize()? != root.canonicalize()?.join(rel) {
            return Err(invalid(format!(
                "{rel} is not a regular file in the repository"
            )));
        }
        if meta.len() > supported::MAX_LOCAL_FILE_BYTES as u64 {
            return Err(invalid(format!("{rel} is larger than 64 KiB")));
        }
        String::from_utf8(std::fs::read(file)?).map_err(|_| invalid(format!("{rel} is not UTF-8")))
    };
    let manifest = read(path)?;
    let procedure = read(&supported::local_procedure_path(manifest.as_bytes())?)?;
    Ok(LocalBundle {
        path: path.to_owned(),
        manifest,
        procedure,
    })
}

/// The repository skills the lock's `repo_local` pins name, as this checkout has them.
fn local_bundles(root: &Path, lock: &SkillLock) -> Vec<LocalBundle> {
    lock.skills
        .iter()
        .filter_map(|p| p.source.repo_local_path())
        .take(supported::MAX_LOCAL_SKILLS)
        .filter_map(|path| read_bundle(root, path).ok())
        .collect()
}

/// The lock on the remote's default branch: `None` when the checkout has no such ref,
/// `Some(None)` when the default branch has no lock file.
fn default_branch_lock(root: &Path) -> Option<Option<SkillLock>> {
    let reference = format!("origin/{}", default_branch(root));
    git(root, &["rev-parse", "--verify", "-q", &reference])?;
    Some(
        git(root, &["show", &format!("{reference}:{LOCK_PATH}")])
            .and_then(|text| SkillLock::parse(text.as_bytes()).ok()),
    )
}

/// The lock of this checkout and its repository skills.
fn checkout() -> Result<(Option<SkillLock>, Vec<LocalSkill>)> {
    let Ok(root) = repo_root(&cwd()?) else {
        return Ok((None, Vec::new()));
    };
    let lock = read_lock(&root)?;
    let local = lock
        .as_ref()
        .map(|l| supported::local_skills(&local_bundles(&root, l)))
        .unwrap_or_default();
    Ok((lock, local))
}

// ---- list, show ------------------------------------------------------------------------

/// "adopted", another status, "pinned at vN" or "not adopted" for one catalog entry.
fn adoption_label(lock: Option<&SkillLock>, local: &[LocalSkill], entry: &CatalogEntry) -> String {
    let Some(lock) = lock else {
        return "not adopted".into();
    };
    let Some(status) = supported::resolve_with(lock, local)
        .into_iter()
        .find(|p| p.pin.name == entry.name)
    else {
        return "not adopted".into();
    };
    if status.pin.workflow_version != entry.workflow_version {
        return format!("pinned at v{}", status.pin.workflow_version);
    }
    match status.status {
        AdoptionStatus::Adopted => "adopted",
        AdoptionStatus::UnknownVersion => "unknown_version",
        AdoptionStatus::UnsupportedSource => "unsupported_source",
        AdoptionStatus::InvalidParams => "invalid_params",
    }
    .into()
}

fn describe(
    entry: &CatalogEntry,
    label: Option<&str>,
    full: bool,
    walkthrough: &[String],
) -> String {
    let a = &entry.applicability;
    let mut out = format!("{} v{}", entry.name, entry.workflow_version);
    if let Some(label) = label {
        let _ = write!(out, " [{label}]");
    }
    let _ = writeln!(out, "\n  {}", entry.summary);
    let _ = writeln!(out, "  Follow when: {}", a.triggers.join("; "));
    if !a.prerequisites.is_empty() {
        let _ = writeln!(out, "  Prerequisites: {}", a.prerequisites.join("; "));
    }
    if !a.not_for.is_empty() {
        let _ = writeln!(out, "  Not for: {}", a.not_for.join("; "));
    }
    for p in &entry.parameters {
        let _ = writeln!(
            out,
            "  Parameter {} ({:?}, default {}): {}",
            p.name, p.kind, p.default, p.description
        );
    }
    if full {
        let _ = writeln!(
            out,
            "  sha256 (bundle of skill.json and SKILL.md): {}",
            entry.sha256
        );
        let _ = writeln!(out, "  How it works:");
        for line in walkthrough {
            let _ = writeln!(out, "    {line}");
        }
        let _ = writeln!(out, "  Procedure:");
        for line in entry.procedure.lines() {
            let _ = writeln!(out, "    {line}");
        }
    } else {
        let _ = writeln!(
            out,
            "  Gates: {}",
            entry
                .gates
                .iter()
                .map(|g| g.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    out
}

/// Embedded skills, then this repository's own, each with its adoption label.
fn listed(lock: Option<&SkillLock>, local: &[LocalSkill]) -> Vec<(CatalogEntry, String)> {
    let label = |e: &CatalogEntry| {
        let status = adoption_label(lock, local, e);
        if e.first_party {
            status
        } else {
            format!("repository skill, {status}")
        }
    };
    supported::catalog()
        .iter()
        .chain(local.iter().map(|l| &l.entry))
        .map(|e| (e.clone(), label(e)))
        .collect()
}

fn list(as_json: bool) -> Result<()> {
    let (lock, local) = checkout()?;
    let rows = listed(lock.as_ref(), &local);
    if as_json {
        let skills: Vec<Value> = rows
            .iter()
            .map(|(e, _)| {
                let mut v = serde_json::to_value(e).unwrap_or(Value::Null);
                v["status"] = json!(adoption_label(lock.as_ref(), &local, e));
                v["adopted"] = json!(v["status"] == "adopted");
                v
            })
            .collect();
        println!("{}", json!({"skills": skills}));
        return Ok(());
    }
    for (e, label) in &rows {
        println!("{}", describe(e, Some(label), false, &[]));
    }
    Ok(())
}

/// The requested version, else the newest embedded one.
fn pick(name: &str, version: Option<u32>) -> Result<&'static CatalogEntry> {
    let versions: Vec<u32> = supported::catalog()
        .iter()
        .filter(|e| e.name == name)
        .map(|e| e.workflow_version)
        .collect();
    let Some(latest) = versions.iter().max() else {
        let names: Vec<&str> = supported::catalog()
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        return Err(invalid(format!(
            "unknown skill {name}; available: {}",
            names.join(", ")
        )));
    };
    let wanted = version.unwrap_or(*latest);
    supported::catalog_entry(name, wanted).ok_or_else(|| {
        invalid(format!(
            "skill {name} has no version {wanted}; available: {versions:?}"
        ))
    })
}

fn show(name: &str, version: Option<u32>, as_json: bool) -> Result<()> {
    let (lock, local) = checkout()?;
    let root = repo_root(&cwd()?).ok();
    // The default branch's lock: `None` when this checkout has no remote default branch ref.
    let default_lock = root.as_deref().and_then(default_branch_lock);
    let names = |l: &SkillLock| {
        l.skills
            .iter()
            .any(|p| p.name == name && p.source.repo_local_path().is_some())
    };
    let repository_skill =
        lock.as_ref().is_some_and(names) || default_lock.iter().flatten().any(names);
    // A repository skill is shown only as the default branch pins it: a branch can re-pin its
    // own edited files, and those must not instruct the agent reviewing that change.
    let entry = if repository_skill && version.is_none() {
        let (Some(root), Some(default_lock)) = (root.as_deref(), default_lock) else {
            println!(
                "{name} is a repository skill, and this checkout has no default branch ref (origin/HEAD) to check its files against, so its procedure is not shown. Read the pinned one from the Hub with MCP `agentscm_skill_list`."
            );
            return Ok(());
        };
        let pinned = default_lock.as_ref().and_then(|l| {
            let pin = l.skills.iter().find(|p| p.name == name)?;
            let path = pin.source.repo_local_path()?;
            let skill = read_bundle(root, path).ok()?.skill().ok()?;
            (skill.entry.sha256 == pin.sha256).then_some(skill)
        });
        let Some(pinned) = pinned else {
            println!(
                "{name} is a repository skill whose files on this branch differ from the default branch's pin in {LOCK_PATH}, so its procedure is not shown. Read the pinned one from the Hub with MCP `agentscm_skill_list`."
            );
            return Ok(());
        };
        pinned.entry
    } else {
        pick(name, version)?.clone()
    };
    let entry = &entry;
    if as_json {
        println!("{}", serde_json::to_value(entry)?);
    } else {
        // The adopted pin's settings change the wording (CI label, merge method).
        let pin = lock.as_ref().and_then(|l| {
            supported::resolve_with(l, &local)
                .into_iter()
                .find(|p| p.pin.sha256 == entry.sha256 && p.status == AdoptionStatus::Adopted)
        });
        let params = entry
            .manifest
            .effective_params(pin.as_ref().and_then(|p| p.pin.params.as_ref()))?;
        let lines = supported::walkthrough(&entry.manifest, Some(&params));
        println!(
            "{}",
            describe(
                entry,
                Some(&adoption_label(lock.as_ref(), &local, entry)),
                true,
                &lines
            )
        );
    }
    Ok(())
}

// ---- add, remove -----------------------------------------------------------------------

/// `key=value` typed by the manifest; `None` means reset to the default.
fn parse_param(entry: &CatalogEntry, raw: &str) -> Result<(String, Option<Value>)> {
    use supported::ParameterType::{Bool, Integer, String as Text};
    let (key, value) = raw
        .split_once('=')
        .ok_or_else(|| invalid(format!("--param {raw:?} must be key=value")))?;
    let def = entry
        .parameters
        .iter()
        .find(|p| p.name == key)
        .ok_or_else(|| {
            let known: Vec<&str> = entry.parameters.iter().map(|p| p.name.as_str()).collect();
            invalid(format!(
                "{} has no parameter {key}; known: {}",
                entry.name,
                known.join(", ")
            ))
        })?;
    if value == "null" {
        return Ok((key.into(), None));
    }
    let typed = match def.kind {
        Text => json!(value),
        Bool => json!(
            value
                .parse::<bool>()
                .map_err(|_| invalid(format!("{key} must be true or false")))?
        ),
        Integer => json!(
            value
                .parse::<i64>()
                .map_err(|_| invalid(format!("{key} must be an integer")))?
        ),
    };
    Ok((key.into(), Some(typed)))
}

fn pin_text(pin: Option<&SkillPin>) -> String {
    pin.map_or_else(
        || "(not adopted)".into(),
        |p| serde_json::to_string_pretty(p).unwrap_or_default(),
    )
}

fn diff(before: &str, after: &str) -> String {
    let mut out = String::new();
    for line in before.lines() {
        let _ = writeln!(out, "- {line}");
    }
    for line in after.lines() {
        let _ = writeln!(out, "+ {line}");
    }
    out
}

fn write_lock_file(root: &Path, lock: &SkillLock) -> Result<()> {
    std::fs::write(root.join(LOCK_PATH), supported::write_lock(lock)?)?;
    Ok(())
}

fn add(name: &str, version: Option<u32>, raw_params: &[String]) -> Result<()> {
    let entry = pick(name, version)?;
    write_pin(name, entry, raw_params, |params| {
        SkillPin::first_party(entry, Some(params))
    })
}

/// Pins the repository skill whose manifest is at `path`; its name must be `name`.
fn add_local(name: &str, path: &str, raw_params: &[String]) -> Result<()> {
    let root = repo_root(&cwd()?)?;
    let skill = read_bundle(&root, path)?.skill()?;
    if supported::catalog()
        .iter()
        .any(|e| e.name.eq_ignore_ascii_case(name))
    {
        return Err(invalid(format!(
            "{name} is a built-in skill's name; a repository skill needs its own name"
        )));
    }
    if skill.entry.name != name {
        return Err(invalid(format!(
            "the manifest at {path} names skill {}, not {name}",
            skill.entry.name
        )));
    }
    write_pin(name, &skill.entry, raw_params, |params| {
        SkillPin::repo_local(&skill, Some(params))
    })
}

/// Applies `raw_params` over the existing pin's, then writes the pin `make` builds.
fn write_pin(
    name: &str,
    entry: &CatalogEntry,
    raw_params: &[String],
    make: impl FnOnce(Params) -> SkillPin,
) -> Result<()> {
    let root = repo_root(&cwd()?)?;
    let mut lock = read_lock(&root)?.unwrap_or(SkillLock {
        version: 1,
        skills: Vec::new(),
    });
    let existing = lock.skills.iter().find(|p| p.name == name).cloned();
    let mut params: Params = existing
        .as_ref()
        .and_then(|p| p.params.clone())
        .unwrap_or_default();
    for raw in raw_params {
        match parse_param(entry, raw)? {
            (key, Some(value)) => {
                params.insert(key, value);
            }
            (key, None) => {
                params.remove(&key);
            }
        }
    }
    entry.manifest.effective_params(Some(&params))?;
    let pin = make(params);
    let (before, after) = (pin_text(existing.as_ref()), pin_text(Some(&pin)));
    supported::upsert_pin(&mut lock, pin);
    write_lock_file(&root, &lock)?;
    println!("{LOCK_PATH}:\n{}", diff(&before, &after));
    println!("Commit {LOCK_PATH}; the lock file in the repository is the adoption.");
    Ok(())
}

fn remove(name: &str) -> Result<()> {
    let root = repo_root(&cwd()?)?;
    let mut lock =
        read_lock(&root)?.ok_or_else(|| invalid("no skills lock file in this repository"))?;
    let before = pin_text(lock.skills.iter().find(|p| p.name == name));
    if !supported::remove_pin(&mut lock, name) {
        return Err(invalid(format!("{name} is not adopted in this repository")));
    }
    write_lock_file(&root, &lock)?;
    println!("{LOCK_PATH}:\n{}", diff(&before, &pin_text(None)));
    println!("Commit {LOCK_PATH} to make the removal effective.");
    Ok(())
}

// ---- Hub calls -------------------------------------------------------------------------

struct Hub {
    base: String,
    /// `owner/name` as the connection records it.
    raw_repo: String,
    repo: String,
    token: String,
}

impl Hub {
    fn for_dir(dir: &Path) -> Result<Self> {
        let (base, raw_repo, token) = client_config::credentials_for_checkout(dir)?;
        Ok(Self {
            base,
            repo: encode_path_segment(&raw_repo),
            raw_repo,
            token,
        })
    }

    async fn call(
        &self,
        method: reqwest::Method,
        tail: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<(u16, Value)> {
        let url = format!("{}/v1/hub/repos/{}/skills/{tail}", self.base, self.repo);
        self.send(method, url, query, body).await
    }

    async fn work_search(&self, branch: &str, cursor: Option<&str>) -> Result<(u16, Value)> {
        let url = format!("{}/v1/hub/standup/work", self.base);
        let mut query = vec![("q", branch), ("limit", "20")];
        if let Some(cursor) = cursor {
            query.push(("cursor", cursor));
        }
        self.send(reqwest::Method::GET, url, &query, None).await
    }

    /// Whether the Hub has `name` adopted for this repository.
    async fn adopted(&self, name: &str) -> Result<bool> {
        let url = format!("{}/v1/hub/skills", self.base);
        let (code, body) = self
            .send(reqwest::Method::GET, url, &[("repo", &self.raw_repo)], None)
            .await?;
        if code != 200 {
            return Err(invalid(format!("the Hub returned status {code}")));
        }
        Ok(body["adoption"]["pins"].as_array().is_some_and(|pins| {
            pins.iter()
                .any(|p| p["name"] == name && p["status"] == "adopted")
        }))
    }

    async fn send(
        &self,
        method: reqwest::Method,
        url: String,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<(u16, Value)> {
        let client = forge_http::client().map_err(|_| invalid("Hub client unavailable"))?;
        let mut request = client
            .request(method, url)
            .query(query)
            .bearer_auth(&self.token)
            .timeout(HUB_TIMEOUT);
        if let Some(body) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(body)?);
        }
        forge_http::send(request, REPLY_BYTES)
            .await
            .map_err(|_| invalid("the Hub is unreachable"))
    }
}

async fn report_adoption() -> Result<()> {
    let dir = cwd()?;
    let root = repo_root(&dir)?;
    let lock =
        read_lock(&root)?.ok_or_else(|| invalid(format!("no {LOCK_PATH} in this repository")))?;
    let hub = Hub::for_dir(&root)?;
    let body = serde_json::to_value(&lock)?;
    let (status, reply) = hub
        .call(reqwest::Method::PUT, "adoption", &[], Some(&body))
        .await?;
    if status == 409 && reply["error"] == "forge_authoritative" {
        println!(
            "Nothing reported: {} Commit and merge {LOCK_PATH} to the default branch.",
            reply["message"]
                .as_str()
                .unwrap_or("the Hub reads the lock from the forge.")
        );
        return Ok(());
    }
    if status == 400 {
        return Err(invalid(format!(
            "the Hub refused the report: {}",
            reply["message"].as_str().unwrap_or("invalid lock file")
        )));
    }
    if status != 200 {
        return Err(invalid(format!(
            "the Hub refused the adoption report (status {status})"
        )));
    }
    let view = reply.get("adoption").unwrap_or(&reply);
    let source = view["source"].as_str().unwrap_or("unknown");
    println!("Hub adoption source now in effect: {source}");
    if source != "reported_by_checkout" {
        println!("Your report was stored but the Hub uses {source} for this repository.");
    }
    Ok(())
}

fn render(view: &RunView) -> String {
    let short = view.head_sha.get(..7).unwrap_or(&view.head_sha);
    let pr = view.pull_request.map_or("none".into(), |n| format!("#{n}"));
    let params = view
        .params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = format!(
        "{} v{} on {} (PR {pr}, head {short})\nParams: {}\n",
        view.skill.name,
        view.skill.workflow_version,
        view.branch,
        if params.is_empty() {
            "defaults"
        } else {
            &params
        }
    );
    for g in &view.gates {
        let state = match g.state {
            GateState::Done => "done",
            GateState::Current => "current",
            GateState::NotReached => "not reached",
        };
        let label = match g.assurance {
            Some(Assurance::SelfReported) => " [self-reported]",
            Some(Assurance::Observed) => " [observed]",
            _ => "",
        };
        let _ = writeln!(out, "  {:<12} {state}{label}", g.id);
    }
    if let Some(check) = &view.merge_check {
        let mut past = check.skipped.clone();
        past.extend(
            check
                .unobserved
                .iter()
                .map(|g| format!("{g} (not observed)")),
        );
        if check.merged_head != check.run_head {
            past.push("evidence for another head".into());
        }
        let _ = writeln!(
            out,
            "Merged past: {}",
            if past.is_empty() {
                "nothing".into()
            } else {
                past.join(", ")
            }
        );
    }
    let _ = writeln!(out, "Next: {}", view.next_action);
    let _ = write!(
        out,
        "Finishing blocked: {}",
        if view.blocks_finish { "yes" } else { "no" }
    );
    out
}

fn decode_run(status: u16, body: Value) -> Result<RunView> {
    if status != 200 {
        return Err(invalid(format!("the Hub returned status {status}")));
    }
    Ok(agentscm::hub::reply::decode(&body)?)
}

async fn status(branch: Option<String>, as_json: bool) -> Result<()> {
    let root = repo_root(&cwd()?)?;
    let branch = branch
        .or_else(|| current_branch(&root))
        .ok_or_else(|| invalid("detached HEAD; pass --branch"))?;
    let hub = Hub::for_dir(&root)?;
    let (code, body) = hub
        .call(
            reqwest::Method::GET,
            "runs/by-branch",
            &[("branch", &branch)],
            None,
        )
        .await?;
    if code == 404 {
        println!(
            "No pr-gate run for branch {branch} yet. Start one by recording the branch gate:\n  agentscm skill evidence --gate branch --kind task_branch --summary \"<what this branch is for>\""
        );
        return Ok(());
    }
    if code != 200 {
        return Err(invalid(format!("the Hub returned status {code}")));
    }
    agentscm::hub::reply::print(&body, as_json, render)?;
    Ok(())
}

struct EvidenceArgs {
    session: Option<String>,
    gate: String,
    kind: String,
    summary: String,
    url: Option<String>,
    pull_request: Option<u64>,
    skill: String,
    detail_json: Option<PathBuf>,
    branch: Option<String>,
}

async fn record(args: EvidenceArgs) -> Result<()> {
    let root = repo_root(&cwd()?)?;
    let branch = args
        .branch
        .or_else(|| current_branch(&root))
        .ok_or_else(|| invalid("detached HEAD; pass --branch"))?;
    let head_sha =
        git(&root, &["rev-parse", "HEAD"]).ok_or_else(|| invalid("no commit at HEAD"))?;
    let kind: EvidenceKind = serde_json::from_value(json!(args.kind))
        .map_err(|_| invalid(format!("unknown evidence kind {}", args.kind)))?;
    let detail: Option<Detail> = match &args.detail_json {
        Some(path) => {
            let mut bytes = Vec::new();
            std::fs::File::open(path)?
                .take(64 * 1024 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > 64 * 1024 {
                return Err(Error::Limit("--detail-json exceeds 64 KiB".into()));
            }
            Some(serde_json::from_slice(&bytes)?)
        }
        None => None,
    };
    let evidence = Evidence {
        skill: Some(args.skill),
        gate: args.gate,
        kind,
        head_sha,
        assurance: Assurance::SelfReported,
        summary: args.summary,
        url: args.url,
        branch: Some(branch.clone()),
        pull_request: args.pull_request,
        detail,
    };
    let hub = Hub::for_dir(&root)?;
    let mut body = serde_json::to_value(&evidence)?;
    if let Some(session) = &args.session {
        body["session"] = json!(session);
    }
    let (code, body) = hub
        .call(reqwest::Method::POST, "evidence", &[], Some(&body))
        .await?;
    if code == 409 {
        return Err(invalid(format!(
            "evidence refused ({}): {}",
            body["error"].as_str().unwrap_or("unknown"),
            body["message"].as_str().unwrap_or("")
        )));
    }
    if code != 200 {
        return Err(invalid(format!(
            "the Hub rejected the evidence (status {code}): {}",
            body["error"].as_str().unwrap_or("")
        )));
    }
    agentscm::hub::reply::print(&body, false, render)?;
    if let (EvidenceKind::IndependentReview, Some(session)) = (kind, &args.session) {
        mark_reviewer(&root, &branch, session);
    }
    println!("Evidence recorded as self-reported.");
    Ok(())
}

// ---- Stop hook -------------------------------------------------------------------------

const RELEASE_HINT: &str = "To stop without recording evidence, pause the branch's Work (`agentscm_work_checkpoint` with kind `pause`) or run `agentscm skill stop --release`.";
const MAX_MARKER_BYTES: u64 = 4096;
const MAX_MARKER_REASON_BYTES: usize = 512;
const MAX_WORK_SEARCH_PAGES: usize = 5;

/// A pass: the hook output that lets the agent stop.
fn allow(why: impl std::fmt::Display) -> Value {
    eprintln!("agentscm skill stop: {why}; not blocking");
    json!({})
}

fn with_release_hint(reason: &str) -> String {
    let suffix = format!("\n\n{RELEASE_HINT}");
    let max_prefix = MAX_REASON.saturating_sub(suffix.chars().count());
    let prefix: String = reason.chars().take(max_prefix).collect();
    format!("{prefix}{suffix}")
}

fn bound_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    &text[..end]
}

#[cfg(test)]
tokio::task_local! {
    static TEST_MARKER_DIR: PathBuf;
}

fn stop_marker_path(subdir: &str, root: &Path, parts: &[&str]) -> Option<PathBuf> {
    use sha2::{Digest, Sha256};
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut h = Sha256::new();
    h.update(canonical.as_os_str().as_encoded_bytes());
    for part in parts {
        h.update([0]);
        h.update(part.as_bytes());
    }
    let key = agentscm::store::hex_encode(&h.finalize());
    #[cfg(test)]
    if let Ok(dir) = TEST_MARKER_DIR.try_with(|dir| dir.clone()) {
        return Some(dir.join(subdir).join(key));
    }
    Some(
        crate::client_config::skill_stop_dir()
            .ok()?
            .join(subdir)
            .join(key),
    )
}

fn defer_marker(root: &Path, branch: &str) -> Option<PathBuf> {
    stop_marker_path("skill-defer", root, &[branch])
}

fn cap_marker(root: &Path, agent: StopAgent, branch: &str, session: &str) -> Option<PathBuf> {
    if session.is_empty() {
        return None;
    }
    stop_marker_path("skill-cap", root, &[agent.name(), branch, session])
}

fn marker_matches_head(path: &Path, head_sha: &str) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_MARKER_BYTES
    {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    value.get("version").and_then(Value::as_u64) == Some(1)
        && value.get("head_sha").and_then(Value::as_str) == Some(head_sha)
}

fn write_head_marker(path: &Path, head_sha: &str, reason: Option<&str>) -> Result<()> {
    let mut payload = json!({"version": 1, "head_sha": head_sha});
    if let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) {
        let mut limit = MAX_MARKER_REASON_BYTES.min(reason.len());
        loop {
            payload["reason"] = json!(bound_bytes(reason, limit));
            let serialized = serde_json::to_string(&payload)?;
            if serialized.len() as u64 <= MAX_MARKER_BYTES || limit == 0 {
                return crate::hub_cli::write_private(path, &serialized);
            }
            limit /= 2;
        }
    }
    crate::hub_cli::write_private(path, &serde_json::to_string(&payload)?)
}

fn release_stop(branch: Option<String>, reason: Option<String>) -> Result<()> {
    let root = repo_root(&cwd()?)?;
    let (branch, head_sha) = match branch {
        Some(branch) => {
            let ref_spec = format!("refs/heads/{branch}^{{commit}}");
            let sha = git(&root, &["rev-parse", "--verify", &ref_spec])
                .ok_or_else(|| invalid(format!("unknown local branch {branch}")))?;
            (branch, sha)
        }
        None => {
            let branch =
                current_branch(&root).ok_or_else(|| invalid("detached HEAD; pass --branch"))?;
            let sha =
                git(&root, &["rev-parse", "HEAD"]).ok_or_else(|| invalid("no commit at HEAD"))?;
            (branch, sha)
        }
    };
    let path = defer_marker(&root, &branch)
        .ok_or_else(|| invalid("cannot locate AgentSCM config directory"))?;
    write_head_marker(&path, &head_sha, reason.as_deref())?;
    let short = head_sha.get(..7).unwrap_or(&head_sha);
    println!(
        "Released stop hook for branch {branch} at {short} (owner deferral; no gate evidence recorded). Making a new commit resumes enforcement."
    );
    Ok(())
}

/// Returns the state (`"paused"`, `"finished"`, or `"handover"`) when the branch's Work is
/// paused or stopped and no active Work remains on that branch across all returned pages.
fn paused_or_stopped_work_state<'a>(pages: &'a [Value], branch: &str) -> Option<&'a str> {
    let mut found = false;
    let mut latest: Option<(i64, i64, &str)> = None;
    for body in pages {
        let items = body.get("items")?.as_array()?;
        for item in items {
            if item.get("branch").and_then(Value::as_str) != Some(branch) {
                continue;
            }
            found = true;
            let state = item.get("state").and_then(Value::as_str).unwrap_or("");
            if state == "active" {
                return None;
            }
            let updated_at = item.get("updated_at").and_then(Value::as_i64).unwrap_or(0);
            let created_at = item.get("created_at").and_then(Value::as_i64).unwrap_or(0);
            let key = (updated_at, created_at);
            if latest.is_none_or(|(u, c, _)| key > (u, c)) {
                latest = Some((updated_at, created_at, state));
            }
        }
    }
    if !found {
        return None;
    }
    match latest.map(|(_, _, s)| s) {
        Some(state @ ("paused" | "finished" | "handover")) => Some(state),
        _ => None,
    }
}

async fn branch_work_stopped_state(hub: &Hub, branch: &str) -> Option<String> {
    let mut pages = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_WORK_SEARCH_PAGES {
        let Ok((200, body)) = hub.work_search(branch, cursor.as_deref()).await else {
            return None;
        };
        if body
            .get("items")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("branch").and_then(Value::as_str) == Some(branch)
                        && item.get("state").and_then(Value::as_str) == Some("active")
                })
            })
        {
            return None;
        }
        let complete = body
            .get("complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let next = body
            .get("next_cursor")
            .and_then(Value::as_str)
            .map(str::to_owned);
        pages.push(body);
        if complete {
            return paused_or_stopped_work_state(&pages, branch).map(str::to_owned);
        }
        cursor = next;
        cursor.as_ref()?;
    }
    None
}

/// Names of the lock's adopted skills that have a gate enforced at Stop. A repository skill
/// counts once its manifest and procedure resolve, as `skill list` shows them.
fn stop_skills(root: &Path, lock: &SkillLock) -> Vec<String> {
    let local = supported::local_skills(&local_bundles(root, lock));
    supported::resolve_with(lock, &local)
        .into_iter()
        .filter(|p| p.status == AdoptionStatus::Adopted)
        .filter(|p| {
            let entry = match p.pin.source.repo_local_path() {
                Some(path) => local.iter().find(|l| l.path == path).map(|l| &l.entry),
                None => supported::catalog_entry_by_sha256(&p.pin.sha256),
            };
            entry.is_some_and(|e| {
                e.manifest
                    .gates
                    .iter()
                    .any(|g| g.enforce.contains(&supported::Enforce::Stop))
            })
        })
        .map(|p| p.pin.name)
        .collect()
}

/// A session that recorded an independent review is not the author, so the author's gates must
/// not hold it. The marker is keyed by that session's native ID, which the Stop hook also
/// receives, so the author's session in the same checkout is still held. A review recorded
/// through MCP leaves no marker and is recognised from the run's evidence instead
/// (`recorded_review`); the marker additionally lets a CLI reviewer skip the stale-base check,
/// which runs before the run is fetched.
fn reviewer_marker(root: &Path, branch: &str, session: &str) -> Option<PathBuf> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(root.as_os_str().as_encoded_bytes());
    h.update([0]);
    h.update(branch.as_bytes());
    h.update([0]);
    h.update(session.as_bytes());
    Some(
        crate::client_config::skill_stop_dir()
            .ok()?
            .join("skill-reviewer")
            .join(agentscm::store::hex_encode(&h.finalize())),
    )
}

fn mark_reviewer(root: &Path, branch: &str, session: &str) {
    let Some(path) = reviewer_marker(root, branch, session) else {
        return;
    };
    // Best effort: without the marker the reviewer is only held until the cap.
    if let Some(dir) = path.parent()
        && std::fs::create_dir_all(dir).is_ok()
    {
        let _ = std::fs::write(path, b"");
    }
}

/// Whether `session` recorded an `independent_review` on this run, however it recorded it.
fn recorded_review(view: &RunView, session: &str) -> bool {
    !session.is_empty()
        && view
            .gates
            .iter()
            .flat_map(|g| &g.evidence)
            .chain(&view.stale_evidence)
            .any(|e| {
                e.session == session
                    && e.evidence.kind == supported::EvidenceKind::IndependentReview
            })
}

enum Verdict {
    Allow,
    Block(String),
}

fn bound(text: &str) -> String {
    text.chars().take(MAX_REASON).collect()
}

/// Only gates the agent can act on block; ci, approval, merge and post_merge never do. A local
/// HEAD the run has not seen blocks at any gate before the merge: the evidence is for an older
/// commit, so the tests and the review must be redone.
fn verdict_for_run(view: &RunView, local_head: Option<&str>, reviewer: bool) -> Verdict {
    let before_merge = view
        .current_gate
        .as_deref()
        .is_some_and(|g| !matches!(g, "merge" | "post_merge"));
    // The stale-head advice below is pr-gate's tests-and-review loop; other skills block on their gate.
    let local_head = local_head.filter(|_| view.skill.name == DEFAULT_SKILL);
    if let Some(local) = local_head.filter(|l| before_merge && *l != view.head_sha) {
        let short = |s: &str| s.chars().take(7).collect::<String>();
        // The hub refuses evidence for a head the run already moved past, so asking for tests on
        // it would loop until the continuation cap.
        let seen = view
            .stale_evidence
            .iter()
            .any(|e| e.evidence.head_sha == local);
        if seen {
            return Verdict::Block(bound(&format!(
                "HEAD is {}, a commit pr-gate already moved past (it last saw {}); the hub refuses evidence for it. Return to {} with `git merge --ff-only {}`, or make a new commit and record tests for that commit (`agentscm skill evidence --gate tests ...`).",
                short(local),
                short(&view.head_sha),
                short(&view.head_sha),
                view.head_sha
            )));
        }
        return Verdict::Block(bound(&format!(
            "HEAD is {} but pr-gate last saw {}. Record tests for {} (`agentscm skill evidence --gate tests ...`); the review must be redone for the new commit.",
            short(local),
            short(&view.head_sha),
            short(local)
        )));
    }
    // A reviewer cannot do the author's step; the review gate itself is theirs to finish.
    let authors_step = view
        .gates
        .iter()
        .any(|g| Some(&g.id) == view.current_gate.as_ref() && g.by == supported::Role::Author);
    if reviewer && authors_step {
        return Verdict::Allow;
    }
    if supported::stop_blocks(view) {
        Verdict::Block(bound(&view.next_action))
    } else {
        Verdict::Allow
    }
}

async fn hub_adopts_any(hub: &Hub, skills: &[String]) -> std::result::Result<bool, String> {
    for name in skills {
        if hub.adopted(name).await.map_err(|e| e.to_string())? {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn decide(
    root: &Path,
    branch: &str,
    default: &str,
    skills: &[String],
    reviewer: bool,
    session: &str,
) -> std::result::Result<Verdict, String> {
    let hub = Hub::for_dir(root).map_err(|e| e.to_string())?;
    let (code, body) = hub
        .call(
            reqwest::Method::GET,
            "runs/by-branch",
            &[("branch", branch)],
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
    let verdict = match code {
        200 => {
            let view = decode_run(code, body).map_err(|e| e.to_string())?;
            // The branch's run may belong to a skill this checkout does not enforce at Stop.
            if !skills.contains(&view.skill.name) {
                return Ok(Verdict::Allow);
            }
            let local_head = git(root, &["rev-parse", "HEAD"]);
            // ponytail: the marker covers a CLI reviewer before the fetch; the evidence covers MCP.
            verdict_for_run(
                &view,
                local_head.as_deref(),
                reviewer || recorded_review(&view, session),
            )
        }
        // No run: a lock the Hub has not adopted yet cannot have one, and must not block.
        404 if !hub_adopts_any(&hub, skills).await? => {
            return Err(format!(
                "Skill {} is pinned in {LOCK_PATH} here but not adopted on the hub yet: adoption takes effect once the lock is on the default branch (forge connected), or run `agentscm skill report-adoption` when no forge is connected",
                skills.join(" and ")
            ));
        }
        // Only a missing run needs the (git-spawning) commit count. Only pr-gate starts a run
        // from the branch gate; a skill that has not started has nothing to block on.
        404 => {
            let pr_gate = skills.iter().any(|s| s == DEFAULT_SKILL)
                && hub
                    .adopted(DEFAULT_SKILL)
                    .await
                    .map_err(|e| e.to_string())?;
            if pr_gate && commits_ahead(root, default).is_some_and(|n| n > 0) {
                Verdict::Block(format!(
                    "This repository adopted pr-gate and branch {branch} has commits but no run. Start it: agentscm skill evidence --gate branch --kind task_branch --summary \"<what this branch is for>\""
                ))
            } else {
                Verdict::Allow
            }
        }
        other => return Err(format!("the Hub returned status {other}")),
    };
    match verdict {
        Verdict::Allow => Ok(Verdict::Allow),
        Verdict::Block(reason) => {
            if let Some(state) = branch_work_stopped_state(&hub, branch).await {
                eprintln!("agentscm skill stop: branch Work is {state}; not blocking");
                return Ok(Verdict::Allow);
            }
            Ok(Verdict::Block(with_release_hint(&reason)))
        }
    }
}

fn refusal_path(data_dir: &Path, root: &Path, parts: &[&str]) -> PathBuf {
    use sha2::{Digest, Sha256};
    let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut h = Sha256::new();
    h.update(canon.as_os_str().as_encoded_bytes());
    for p in parts {
        h.update([0]);
        h.update(p.as_bytes());
    }
    let k = agentscm::store::hex_encode(&h.finalize());
    data_dir.join("stale-base-refusals").join(k)
}

fn read_refusals(path: &Path, head: &str) -> u32 {
    let ok = std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() <= MAX_MARKER_BYTES);
    let s = ok.then(|| std::fs::read_to_string(path).ok()).flatten();
    match s.as_deref().and_then(|s| s.split_once('\n')) {
        Some((h, n)) if h == head => n.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

pub async fn stop(data_dir: &Path, agent: StopAgent, stdin: impl Read) -> Value {
    let config = crate::hub_cli::config_dir().ok();
    stop_in(data_dir, config.as_deref(), agent, stdin).await
}

pub(crate) async fn stop_in(
    data_dir: &Path,
    savings_config: Option<&Path>,
    agent: StopAgent,
    mut stdin: impl Read,
) -> Value {
    let mut bytes = Vec::new();
    if stdin
        .by_ref()
        .take(64 * 1024 + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return allow("cannot read hook input");
    }
    let input = match StopInput::read(&bytes[..]) {
        Ok(input) => input,
        Err(e) => return allow(e),
    };
    let dir = input.cwd.clone().or_else(|| std::env::current_dir().ok());
    let Some(root) = dir.as_deref().and_then(|d| repo_root(d).ok()) else {
        // Silent: the plugin runs this at every turn end, in repositories of every kind.
        return json!({});
    };
    let skills = match read_lock(&root) {
        Ok(Some(lock)) => stop_skills(&root, &lock),
        Ok(None) => Vec::new(),
        Err(e) => return allow(format!("unreadable lock file: {e}")),
    };
    let stale_base_enabled = stale_base_gate_enabled(&root);
    if skills.is_empty() && !stale_base_enabled {
        return json!({});
    }
    let Some(branch) = current_branch(&root) else {
        return json!({});
    };
    let default = default_branch(&root);
    if branch == default {
        return json!({});
    }
    let local_head = git(&root, &["rev-parse", "HEAD"]);
    let session_key = input.session_id.as_deref().unwrap_or("");
    if let Some(head) = local_head.as_deref() {
        if defer_marker(&root, &branch).is_some_and(|path| marker_matches_head(&path, head)) {
            return allow("owner deferred stop hook for this HEAD");
        }
        if cap_marker(&root, agent, &branch, session_key)
            .is_some_and(|path| marker_matches_head(&path, head))
        {
            return allow(format!(
                "stop-hook {}-attempt limit already reached for this session on this HEAD",
                agent_stop::MAX_STOP_ROUNDS
            ));
        }
    }
    let guard = match agent_stop::prepare(data_dir, agent, Some(&root), &branch, &bytes[..]) {
        Ok(Prepared::Done(mut output)) => {
            if agent == StopAgent::Cursor
                && input.stop_hook_active
                && agent_stop::cap_reached(data_dir, agent, session_key, Some(&root), &branch)
            {
                if let Some(head) = local_head.as_deref()
                    && let Some(path) = cap_marker(&root, agent, &branch, session_key)
                {
                    let _ = write_head_marker(&path, head, Some("8-attempt cap reached"));
                }
                return output;
            }
            if output.get("continue") == Some(&json!(false))
                && output
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .is_some_and(|reason| {
                        reason.contains(&format!(
                            "after {} automatic attempts",
                            agent_stop::MAX_STOP_ROUNDS
                        ))
                    })
            {
                let persisted = local_head
                    .as_deref()
                    .and_then(|head| {
                        let path = cap_marker(&root, agent, &branch, session_key)?;
                        Some(write_head_marker(&path, head, Some("8-attempt cap reached")).is_ok())
                    })
                    .unwrap_or(false);
                let head_note = local_head
                    .as_deref()
                    .map(|h| format!(" on HEAD {}", h.get(..7).unwrap_or(h)))
                    .unwrap_or_default();
                let persistence_note = if persisted {
                    "This session will not be blocked again on this HEAD."
                } else {
                    "Future turns may still block unless you release the hook."
                };
                output["stopReason"] = json!(format!(
                    "AgentSCM skill stop gave up after {} automatic attempts{head_note}. Stopping is allowed without recording evidence. {persistence_note} {RELEASE_HINT}",
                    agent_stop::MAX_STOP_ROUNDS
                ));
            }
            return output;
        }
        Ok(Prepared::Run(guard)) => guard,
        Err(e) => return allow(e),
    };
    let reviewer = input.session_id.as_deref().is_some_and(|session| {
        reviewer_marker(&root, &branch, session).is_some_and(|marker| marker.exists())
    });
    if !reviewer && stale_base_enabled {
        #[cfg(unix)]
        fn is_exec(p: &Path) -> bool {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        }
        #[cfg(not(unix))]
        fn is_exec(p: &Path) -> bool {
            std::fs::metadata(p).is_ok_and(|m| m.is_file())
        }
        let git_exe = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
            .filter(|d| d.is_absolute())
            .map(|d| d.join(if cfg!(unix) { "git" } else { "git.exe" }))
            .chain(cfg!(unix).then(|| PathBuf::from("/usr/bin/git")))
            .find(|p| is_exec(p));
        if let Some(git_bin) = git_exe {
            let budget = guard.remaining_warm_budget().min(STOP_BUDGET);
            let p = refusal_path(data_dir, &root, &[agent.name(), &branch, session_key]);
            let stale_head = git(
                &root,
                &[
                    "--no-replace-objects",
                    "rev-parse",
                    "--verify",
                    "HEAD^{commit}",
                ],
            );
            let prior = stale_head.as_deref().map_or(0, |h| read_refusals(&p, h));
            let req = StaleBaseCheckRequest {
                git: git_bin,
                repository: root.clone(),
                remote: "origin".into(),
                default_branch: default.clone(),
                target_branch: default.clone(),
                enabled: true,
                human_driven: false,
                host_has_stop_hook: true,
                peer_only_conflict: false,
                prior_refusals_for_head: prior,
                timeout: budget,
            };
            match tokio::task::spawn_blocking(move || stale_base_stop_check(&req)).await {
                Ok(StaleBaseVerdict::AstAutoMerged) => {
                    if let Some(config) = savings_config {
                        let sid = if session_key.is_empty() {
                            "stop-ast-merge"
                        } else {
                            session_key
                        };
                        agentscm_client::savings_ledger::record_event(
                            config,
                            sid,
                            agentscm_client::savings_ledger::SavingsKind::AstAutoMerge,
                        );
                    }
                }
                Ok(StaleBaseVerdict::Refuse {
                    head_sha: h,
                    imperative_line: l,
                    ..
                }) => {
                    let n = read_refusals(&p, &h).saturating_add(1);
                    let _ = crate::hub_cli::write_private(&p, &format!("{h}\n{n}"));
                    let reason = with_release_hint(&l);
                    let res = json!({"failures": [], "next_action": reason});
                    let mut out = guard
                        .finish(&res, "Run `agentscm skill status`.", MAX_REASON)
                        .unwrap_or_else(allow);
                    if out["decision"] == "block" {
                        out["reason"] = json!(reason);
                    } else if out.get("followup_message").is_some() {
                        out["followup_message"] = json!(reason);
                    }
                    return out;
                }
                _ => {}
            }
        }
    }
    if skills.is_empty() {
        let res = json!({"receipt": "allow", "workspace_changed_during_run": false});
        return guard
            .finish(&res, "Run `agentscm skill status`.", MAX_REASON)
            .unwrap_or_else(allow);
    }
    let decided = tokio::time::timeout(
        STOP_BUDGET,
        decide(&root, &branch, &default, &skills, reviewer, session_key),
    )
    .await
    .unwrap_or_else(|_| Err("the Hub did not answer in time".into()));
    let result = match decided {
        Ok(Verdict::Block(reason)) => json!({"failures": [], "next_action": reason}),
        Ok(Verdict::Allow) => json!({"receipt": "allow", "workspace_changed_during_run": false}),
        Err(e) => return allow(e),
    };
    let reason = result["next_action"].as_str().map(str::to_owned);
    match guard.finish(&result, "Run `agentscm skill status`.", MAX_REASON) {
        Ok(mut out) => {
            // The guard wraps the reason as JSON; the agent should read the plain action.
            if let Some(reason) = reason {
                if out["decision"].as_str() == Some("block") {
                    out["reason"] = json!(reason);
                } else if out.get("followup_message").is_some() {
                    out["followup_message"] = json!(reason);
                }
            }
            out
        }
        Err(e) => allow(e),
    }
}

#[cfg(test)]
#[path = "skill_cli_test.rs"]
mod skill_cli_test;

#[cfg(test)]
mod tests {
    use super::*;

    fn pr_gate() -> &'static CatalogEntry {
        pick("pr-gate", None).unwrap()
    }

    #[test]
    fn params_are_typed_by_the_manifest() {
        let e = pr_gate();
        assert_eq!(
            parse_param(e, "ci_label=ci-extended").unwrap().1,
            Some(json!("ci-extended"))
        );
        assert_eq!(
            parse_param(e, "retarget_stacked=false").unwrap().1,
            Some(json!(false))
        );
        assert_eq!(parse_param(e, "ci_label=null").unwrap().1, None);
        assert!(parse_param(e, "retarget_stacked=maybe").is_err());
        assert!(parse_param(e, "nope=1").is_err());
        assert!(parse_param(e, "ci_label").is_err());
    }

    #[test]
    fn enum_values_and_unknown_skills_are_refused() {
        let e = pr_gate();
        let mut p = Params::new();
        p.insert("merge_method".into(), json!("octopus"));
        assert!(e.manifest.effective_params(Some(&p)).is_err());
        assert!(pick("nope", None).is_err());
        assert!(pick("pr-gate", Some(99)).is_err());
    }

    #[test]
    fn diff_marks_both_sides() {
        assert_eq!(diff("a", "b"), "- a\n+ b\n");
    }
}
