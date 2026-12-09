//! Materialize an isolated checkout after the Hub reports another writer.
use crate::client_config::main_checkout;
use crate::quickstart::process;
use agentscm::{Error, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn conflict(message: &str) -> Error {
    Error::Conflict(message.into())
}

fn git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    // In particular, never inherit GIT_DIR, GIT_INDEX_FILE or GIT_WORK_TREE from the caller.
    cmd.env_clear();
    for key in [
        "PATH",
        "HOME",
        "USERPROFILE",
        "SYSTEMROOT",
        "PATHEXT",
        "TMP",
        "TEMP",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "PROGRAMDATA",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .arg("-C")
        .arg(git_path(root))
        .args([
            "--no-replace-objects",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "submodule.recurse=false",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ]);
    cmd
}

// Git for Windows needs ordinary drive and UNC paths when registering a new worktree.
fn git_path(path: &Path) -> std::ffi::OsString {
    #[cfg(windows)]
    if let Some(text) = path.to_str() {
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{unc}").into();
        }
        if let Some(drive) = text.strip_prefix(r"\\?\") {
            return drive.into();
        }
    }
    path.as_os_str().into()
}

struct GitBudget {
    deadline: Instant,
}

impl GitBudget {
    fn new() -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(20),
        }
    }

    fn output(&self, cmd: &mut Command) -> Result<process::Output> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(conflict("Git worktree preparation timed out"));
        }
        let out = process::run(cmd, remaining)
            .map_err(|_| conflict("could not run Git for checkout preparation"))?;
        if out.timed_out {
            return Err(conflict("Git worktree preparation timed out"));
        }
        if out.incomplete || out.truncated || !out.stdout_valid_utf8 {
            return Err(conflict(
                "Git worktree preparation could not verify complete command output",
            ));
        }
        Ok(out)
    }

    fn checked(&self, cmd: &mut Command, failure: &str) -> Result<process::Output> {
        let output = self.output(cmd)?;
        if output.success {
            Ok(output)
        } else {
            Err(conflict(failure))
        }
    }

    fn value(&self, root: &Path, args: &[&str]) -> Result<Option<String>> {
        let out = self.output(git(root).args(args))?;
        Ok(out.success.then_some(out.stdout))
    }
}

fn resolve(budget: &GitBudget, root: &Path, base: Option<&str>) -> Result<String> {
    let base = match base {
        Some(base) => base.to_owned(),
        None => budget
            .value(
                root,
                &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
            )?
            .unwrap_or_else(|| "refs/heads/main".into()),
    };
    budget
        .value(
            root,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{base}^{{commit}}"),
            ],
        )?
        .filter(|oid| matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| {
            conflict("the worktree needs a known local base commit; supply the intended base")
        })
}

// Query configuration in the target checkout, including conditional includes. Fail a checkout
// that needs an external filter so we never execute it or silently substitute unfiltered bytes.
fn checkout_command(budget: &GitBudget, target: &Path) -> Result<Command> {
    let filters = budget.output(git(target).args([
        "config",
        "--null",
        "--name-only",
        "--get-regexp",
        r"^filter\..*\.(smudge|clean|process)$",
    ]))?;
    if !filters.success && filters.code != Some(1) {
        return Err(conflict("cannot inspect this checkout's Git filters"));
    }
    let names = filters
        .stdout
        .split_terminator('\0')
        .filter_map(|key| key.rsplit_once('.').map(|(driver, _)| driver))
        .collect::<BTreeSet<_>>();
    let mut cmd = git(target);
    // A repository may configure core.worktree. Every index/checkout operation here is
    // explicitly tied to the physical directory the client verified.
    cmd.env("GIT_WORK_TREE", git_path(target));
    for driver in names {
        for key in ["process=", "smudge=", "clean=", "required=true"] {
            cmd.arg("-c").arg(format!("{driver}.{key}"));
        }
    }
    Ok(cmd)
}

fn private_dir(budget: &GitBudget, target: &Path) -> Result<PathBuf> {
    budget
        .value(target, &["rev-parse", "--absolute-git-dir"])?
        .map(PathBuf::from)
        .ok_or_else(|| conflict("cannot verify the assigned worktree's Git directory"))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Assignment {
    key: String,
    requested: Option<String>,
    branch: String,
    revision: String,
}

fn reuse(
    budget: &GitBudget,
    root: &Path,
    target: &Path,
    digest: &str,
    requested: Option<&str>,
    base: Option<&str>,
) -> Result<bool> {
    let saved = fs::File::open(private_dir(budget, target)?.join("agentscm-assignment"))?;
    let assignment: Assignment = serde_json::from_reader(std::io::Read::take(saved, 16 * 1024))?;
    Ok(assignment.key == digest
        && (assignment.requested.as_deref() == requested || requested == Some(&assignment.branch))
        && budget.value(target, &["symbolic-ref", "--quiet", "HEAD"])?
            == Some(format!("refs/heads/{}", assignment.branch))
        && (base.is_none() || resolve(budget, root, base)? == assignment.revision))
}

// When a caller names the branch checked out by the incumbent, its committed tip is an
// unambiguous base only if the checkout is clean. Checking filters and submodule contents can
// run user commands. Require an explicit base when cleanliness cannot be established safely.
fn clean_checkout(budget: &GitBudget, root: &Path) -> Result<bool> {
    let entries = budget.checked(
        git(root).args(["ls-files", "--format=%(objectmode)"]),
        "cannot inspect the occupied checkout index",
    )?;
    if entries.stdout.lines().any(|mode| mode == "160000") {
        return Ok(false);
    }
    let status = budget.output(checkout_command(budget, root)?.args([
        "status",
        "--porcelain=v1",
        "--untracked-files=normal",
        "--ignore-submodules=all",
    ]))?;
    Ok(status.success && status.stdout.is_empty())
}

/// The caller must have a checkout collision, a stable assignment key, and permission to move.
/// This returns a destination. The caller still has to verify the next edit actually targets it.
fn prepare(
    budget: &GitBudget,
    root: &Path,
    assignment: &str,
    branch: Option<&str>,
    base: Option<&str>,
) -> Result<PathBuf> {
    if assignment.is_empty() {
        return Err(conflict("a worktree assignment needs a stable identity"));
    }
    let root = root.canonicalize()?;
    let main = main_checkout(&root);
    if !main.join(".git").is_dir() || main.join(".git").symlink_metadata()?.is_symlink() {
        return Err(conflict(
            "cannot establish the main Git checkout for this assignment",
        ));
    }
    let mut hash = Sha256::new();
    hash.update(main.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(assignment.as_bytes());
    let digest = agentscm::store::hex_encode(&hash.finalize());
    let key = &digest[..32];
    let generated = format!("agentscm/work-{key}");
    let requested = branch;
    let branch = requested.unwrap_or(&generated);
    if branch.starts_with('-')
        || budget
            .value(&main, &["check-ref-format", "--branch", branch])?
            .as_deref()
            != Some(branch)
    {
        return Err(conflict(
            "the assigned worktree needs a literal Git branch name",
        ));
    }
    let parent = main
        .parent()
        .ok_or_else(|| conflict("the checkout has no sibling directory"))?;
    let target = parent.join(format!("agentscm-work-{key}"));

    // A process lock also prevents concurrent retries from observing an incomplete initialization.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(main.join(".git").join("agentscm-worktree.lock"))?;
    lock.try_lock().map_err(|_| {
        conflict(
            "another process is preparing a worktree for this repository; retry the same start",
        )
    })?;
    match fs::symlink_metadata(&target) {
        Ok(metadata) => {
            if metadata.is_dir()
                && main_checkout(&target) == main
                && reuse(budget, &root, &target, &digest, requested, base).unwrap_or(false)
            {
                return Ok(target);
            }
            return Err(conflict(
                "the assigned directory already exists and its ownership, branch or initialization cannot be verified; inspect it before retrying",
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let requested_ref = format!("refs/heads/{branch}");
    let current = requested.is_some()
        && budget
            .value(&root, &["symbolic-ref", "--quiet", "HEAD"])?
            .as_deref()
            == Some(&requested_ref);
    let branch = if current { generated.as_str() } else { branch };
    let oid = if current && base.is_none() {
        let head = resolve(budget, &root, Some(&requested_ref))?;
        if !clean_checkout(budget, &root)?
            || budget
                .value(&root, &["symbolic-ref", "--quiet", "HEAD"])?
                .as_deref()
                != Some(&requested_ref)
            || resolve(budget, &root, Some("HEAD"))? != head
        {
            return Err(conflict(
                "the requested branch is checked out and may have local changes. Supply the intended committed base or stay in this checkout and coordinate with its holder",
            ));
        }
        head
    } else {
        resolve(budget, &root, base)?
    };
    if budget
        .value(
            &main,
            &["show-ref", "--verify", &format!("refs/heads/{branch}")],
        )?
        .is_some()
    {
        return Err(conflict(
            "the requested branch already exists; explicitly select its existing checkout or choose a new branch",
        ));
    }
    // Prepare in a fresh private temporary directory. A filter or checkout failure may leave
    // partially materialized files. No client ever receives this staging path.
    let staging = tempfile::Builder::new()
        .prefix(".agentscm-prepare-")
        .tempdir_in(parent)?;
    let scratch = staging.path();
    budget.checked(
        git(&root)
            .args(["worktree", "add", "--no-checkout", "--detach", "--"])
            .arg(git_path(scratch))
            .arg(&oid),
        "Git could not register a dedicated linked worktree",
    )?;
    let private = private_dir(budget, scratch)?.canonicalize()?;
    let initialize = || -> Result<()> {
        if main_checkout(scratch) != main
            || !private.starts_with(main.join(".git").join("worktrees").canonicalize()?)
        {
            return Err(conflict(
                "Git registered a checkout outside the assigned repository",
            ));
        }
        budget.checked(
            checkout_command(budget, scratch)?.args(["read-tree", "--reset", "-u", "HEAD"]),
            "Git could not populate the dedicated worktree without external filters; resolve the checkout configuration or supply a prepared worktree",
        )?;
        // A move or branch-creation failure is recoverable: until the branch is attached, the
        // scratch checkout contains only this invocation's copy of the selected commit.
        budget.checked(
            git(&main)
                .args(["worktree", "move", "--"])
                .arg(git_path(scratch))
                .arg(git_path(&target)),
            "Git could not move the prepared worktree to its assigned location",
        )?;
        if main_checkout(&target) != main
            || private_dir(budget, &target)?.canonicalize()? != private
        {
            return Err(conflict(
                "the prepared worktree is outside its assigned location",
            ));
        }
        // Create the receipt first. A retry accepts it only once the correct branch is attached.
        let assignment = Assignment {
            key: digest.clone(),
            requested: requested.map(str::to_owned),
            branch: branch.to_owned(),
            revision: oid.clone(),
        };
        fs::write(
            private.join("agentscm-assignment"),
            serde_json::to_vec(&assignment)?,
        )?;
        budget.checked(
            checkout_command(budget, &target)?.args(["switch", "--no-track", "-c", branch]),
            "Git could not attach the new worktree to an unused branch; inspect the assigned checkout",
        )?;
        Ok(())
    };
    if let Err(error) = initialize() {
        if scratch.exists() && main_checkout(scratch) == main {
            let _ = budget.output(
                git(&main)
                    .args(["worktree", "remove", "--force", "--"])
                    .arg(git_path(scratch)),
            );
        }
        // A failed branch attachment can leave the already-moved checkout. Remove only our
        // verified worktree, and let Git refuse removal if anyone has since changed its files.
        if main_checkout(&target) == main
            && private_dir(budget, &target)
                .ok()
                .and_then(|dir| dir.canonicalize().ok())
                .as_ref()
                == Some(&private)
            && let Ok(mut cmd) = checkout_command(budget, &target)
        {
            let _ = budget.output(
                cmd.args(["worktree", "remove", "--"])
                    .arg(git_path(&target)),
            );
        }
        return Err(error);
    }
    Ok(target)
}

/// Provide the same portable next step to MCP and CLI callers; a prepared directory does not
/// itself change a client's working directory or grant a scope reservation.
pub(crate) fn guidance(
    root: &Path,
    assignment: &str,
    branch: Option<&str>,
    base: Option<&str>,
    stay: bool,
) -> String {
    if stay {
        return "The checkout already has an independent writer and your instructions require staying here. Wait for the holder to release it or coordinate with the holder before writing.".into();
    }
    let budget = GitBudget::new();
    match prepare(&budget, root, assignment, branch, base).and_then(|path| {
        let branch = budget
            .value(&path, &["symbolic-ref", "--quiet", "HEAD"])?
            .and_then(|reference| reference.strip_prefix("refs/heads/").map(str::to_owned))
            .ok_or_else(|| conflict("the assigned worktree's branch cannot be verified"))?;
        let path = git_path(&path)
            .into_string()
            .map_err(|_| conflict("the client cannot represent the assigned checkout path"))?;
        Ok((path, branch))
    }) {
        Ok((path, branch)) => format!(
            "A dedicated Git worktree is ready. Direct the session and all edit and shell tools to root {} on branch {}. Retry the original request with that root and branch. Wait for successful admission before writing. If the client cannot target that checkout, stop and report the conflict.",
            serde_json::json!(path),
            serde_json::json!(branch)
        ),
        Err(error) => format!(
            "Checkout isolation is pending: {error}. Resolve the assignment and retry before writing."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(root: &Path, args: &[&str]) -> String {
        GitBudget::new()
            .checked(git(root).args(args), "test git failed")
            .unwrap()
            .stdout
    }

    fn repo(parent: &Path) -> PathBuf {
        let repo = parent.join("repo");
        fs::create_dir(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["config", "commit.gpgSign", "false"]);
        run(&repo, &["config", "user.name", "AgentSCM"]);
        run(&repo, &["config", "user.email", "fixture@example.invalid"]);
        fs::write(repo.join("file"), "committed").unwrap();
        run(&repo, &["add", "file"]);
        run(&repo, &["commit", "-qm", "fixture"]);
        repo
    }

    #[cfg(unix)]
    #[test]
    fn stalled_git_is_reaped_and_the_assignment_lock_can_be_reacquired() {
        let dir = tempfile::tempdir().unwrap();
        let root = repo(dir.path());
        let lock_path = root.join(".git/agentscm-worktree.lock");
        let attempt = || -> Result<()> {
            let lock = fs::File::create(&lock_path)?;
            lock.try_lock().unwrap();
            let budget = GitBudget {
                deadline: Instant::now() + Duration::from_millis(100),
            };
            budget.output(Command::new("sleep").arg("30"))?;
            Ok(())
        };
        assert!(attempt().unwrap_err().to_string().contains("timed out"));
        assert!(prepare(&GitBudget::new(), &root, "retry", None, None).is_ok());
    }

    #[test]
    fn retry_reuses_worktree_and_preserves_original_dirty_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = repo(dir.path());
        run(&root, &["switch", "-qc", "first-writer"]);
        fs::write(root.join("file"), "staged").unwrap();
        run(&root, &["add", "file"]);
        fs::write(root.join("file"), "unstaged").unwrap();
        fs::write(root.join("untracked"), "scratch").unwrap();
        let index = fs::read(root.join(".git/index")).unwrap();
        let work = prepare(
            &GitBudget::new(),
            &root,
            "second",
            Some("feature/two"),
            None,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(work.join("file")).unwrap(), "committed");
        assert!(!work.join("untracked").exists());
        fs::write(work.join("mine"), "in progress").unwrap();
        assert_eq!(
            prepare(
                &GitBudget::new(),
                &root,
                "second",
                Some("feature/two"),
                None
            )
            .unwrap(),
            work
        );
        assert_eq!(
            fs::read_to_string(work.join("mine")).unwrap(),
            "in progress"
        );
        assert!(prepare(&GitBudget::new(), &root, "second", Some("other"), None).is_err());
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
        assert_eq!(
            run(&root, &["branch", "--show-current"]).trim(),
            "first-writer"
        );
        assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "unstaged");
        assert_eq!(
            fs::read_to_string(root.join("untracked")).unwrap(),
            "scratch"
        );
    }

    #[test]
    fn refuse_unknown_base_and_existing_branch_without_mutating_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = repo(dir.path());
        let before = run(&root, &["worktree", "list", "--porcelain"]);
        run(&root, &["branch", "other"]);
        assert!(prepare(&GitBudget::new(), &root, "new", Some("other"), None).is_err());
        run(&root, &["branch", "-m", "unpublished"]);
        assert!(prepare(&GitBudget::new(), &root, "new", None, None).is_err());
        assert!(guidance(&root, "new", None, Some("HEAD"), true).contains("require staying"));
        assert_eq!(
            before
                .lines()
                .filter(|l| l.starts_with("worktree "))
                .count(),
            1
        );
        assert_eq!(
            run(&root, &["worktree", "list", "--porcelain"])
                .lines()
                .filter(|l| l.starts_with("worktree "))
                .count(),
            1
        );
        assert!(
            guidance(&root, "new", None, Some("HEAD"), false)
                .contains("dedicated Git worktree is ready")
        );
    }

    #[test]
    fn current_branch_gets_a_new_branch_and_requires_an_explicit_base_if_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let root = repo(dir.path());
        run(&root, &["switch", "-qc", "incumbent"]);
        fs::write(root.join("file"), "on the incumbent branch").unwrap();
        run(&root, &["commit", "-qam", "incumbent commit"]);
        let work = prepare(&GitBudget::new(), &root, "second", Some("incumbent"), None).unwrap();
        assert_ne!(
            run(&work, &["branch", "--show-current"]).trim(),
            "incumbent"
        );
        assert_eq!(
            run(&work, &["rev-parse", "HEAD"]),
            run(&root, &["rev-parse", "HEAD"])
        );
        fs::write(root.join("file"), "not committed").unwrap();
        assert_eq!(
            prepare(&GitBudget::new(), &root, "second", Some("incumbent"), None).unwrap(),
            work
        );
        assert!(prepare(&GitBudget::new(), &root, "third", Some("incumbent"), None).is_err());
        let other = prepare(
            &GitBudget::new(),
            &root,
            "third",
            Some("incumbent"),
            Some("main"),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(other.join("file")).unwrap(), "committed");
        assert_eq!(
            fs::read_to_string(root.join("file")).unwrap(),
            "not committed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn checkout_never_executes_repository_filters_or_hooks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = repo(dir.path());
        let hook = root.join(".git/hooks/post-checkout");
        let touched = dir.path().join("invoked");
        let script = "touch ../invoked";
        fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join(".gitattributes"), "file filter=fixture\n").unwrap();
        run(&root, &["add", ".gitattributes"]);
        run(&root, &["commit", "-qm", "filtered"]);
        run(&root, &["config", "filter.fixture.smudge", script]);
        assert!(prepare(&GitBudget::new(), &root, "filtered", None, None).is_err());
        assert!(!touched.exists());
        run(&root, &["config", "--unset", "filter.fixture.smudge"]);
        let _ = prepare(&GitBudget::new(), &root, "filtered", None, None).unwrap();
        assert!(!touched.exists());
    }
}
