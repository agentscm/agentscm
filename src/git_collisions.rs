//! Read-only early collision warnings between in-flight Git work.
//!
//! In-flight work is a branch with commits beyond the base, or a worktree with
//! uncommitted changes. Two items that touch the same path are `same-file`; when
//! Git's own merge machinery reports a conflict between two branch tips they are
//! `conflict`. Same-file is not proof of conflict, and clones or branches that
//! were never fetched into this repository are invisible. Git runs through the
//! shared snapshot command layer (cleared environment, hooks and fsmonitor off, no
//! pathspec magic). Repository-configured clean filters (`git status`) and merge
//! drivers (`merge-tree`) still run as they would in the user's shell, so only
//! point this at repositories you trust. The only repository write is `merge-tree`
//! adding unreferenced objects.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::git_snapshot::Git;
use crate::hub::advice::LandingFacts;
use crate::hub::coordination::PickupState;
use crate::hub::hook::OBSERVED_PATHS;
use crate::{Error, Result};

pub const PROFILE: &str = "agentscm-git-collisions/v1";

const OUTPUT: u64 = 16 * 1024 * 1024;
const MAX_ITEMS: usize = 200;
const MAX_SHARED_PATHS: usize = 50;
/// Past this many changed paths the squash check is skipped and the branch is scanned.
const MAX_EQUIVALENCE_PATHS: usize = 5_000;
/// `--no-lazy-fetch` (shared command layer) needs 2.43; `merge-tree --write-tree` needs 2.38.
const MIN_GIT: (u32, u32) = (2, 43);

#[derive(Clone, Debug)]
pub struct Request {
    /// Absolute path of the Git executable.
    pub git: PathBuf,
    /// A working directory of the repository.
    pub repository: PathBuf,
    pub base: Option<String>,
    /// Empty means every local and remote branch.
    pub refs: Vec<String>,
    pub worktrees: bool,
    /// With empty `refs`, skip branches whose tip was committed more than this many days ago.
    pub active_days: Option<u32>,
    /// With empty `refs`, also scan branches whose changes the base already has through a squash
    /// or rebase merge. Off by default; branches merged into the base by ancestry never appear.
    pub include_merged: bool,
    /// Stop at this instant and mark the report `truncated: "deadline"`.
    pub deadline: Option<Instant>,
    /// Stop adding collisions before the compact JSON report exceeds this many
    /// bytes, and mark it `truncated: "output"`.
    pub max_bytes: Option<usize>,
    /// Also check each branch tip against the base and add `merge_order`. Costs one more
    /// `merge-tree` per branch.
    pub merge_order: bool,
}

struct Item {
    id: String,
    kind: &'static str,
    /// Branch tip, or the worktree's `HEAD`.
    commit: String,
    refs: Vec<String>,
    worktree: Option<String>,
    paths: BTreeSet<String>,
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn nul_fields(out: &[u8]) -> impl Iterator<Item = String> + '_ {
    out.split(|b| *b == 0).filter(|f| !f.is_empty()).map(lossy)
}

/// Probed without the shared layer, whose `--no-lazy-fetch` is itself new Git.
fn git_version(exe: &Path) -> Result<String> {
    if !exe.is_absolute() {
        return Err(Error::Invalid(
            "git executable path must be absolute".into(),
        ));
    }
    let out = std::process::Command::new(exe)
        .arg("--version")
        .env_clear()
        .output()?;
    if !out.status.success() {
        return Err(Error::Invalid(format!(
            "{} --version failed",
            exe.display()
        )));
    }
    Ok(lossy(&out.stdout).trim_end().to_owned())
}

fn parse_version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split_whitespace().nth(2)?.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Resolves a user-supplied name to a full commit ID; later calls use only IDs.
fn resolve(git: &Git, name: &str) -> Result<String> {
    if name.is_empty() || name.starts_with('-') {
        return Err(Error::Invalid(format!("invalid ref name {name:?}")));
    }
    let spec = format!("{name}^{{commit}}");
    let args = [
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &spec,
    ];
    git.text(&args)
        .map_err(|_| Error::Invalid(format!("{name} does not resolve to a commit")))
}

/// The Git version string, or an error when it is older than the shared command layer needs.
fn supported_version(exe: &Path) -> Result<String> {
    let version = git_version(exe)?;
    match parse_version(&version) {
        Some(found) if found >= MIN_GIT => Ok(version),
        _ => Err(Error::Invalid(format!(
            "Git 2.43 or newer is required; found {version:?}"
        ))),
    }
}

/// The base's name and commit: the given ref, else origin/HEAD, else main.
fn resolve_base(git: &Git, name: Option<&str>) -> Result<(String, String)> {
    match name {
        Some(name) => Ok((name.to_owned(), resolve(git, name)?)),
        None => ["origin/HEAD", "main"]
            .iter()
            .find_map(|name| Some((name.to_string(), resolve(git, name).ok()?)))
            .ok_or_else(|| Error::Invalid("no origin/HEAD or main; pass --base".into())),
    }
}

fn short(name: &str) -> &str {
    let name = name.strip_prefix("refs/").unwrap_or(name);
    name.strip_prefix("heads/")
        .or_else(|| name.strip_prefix("remotes/"))
        .unwrap_or(name)
}

enum Scanned {
    /// No commits beyond the base.
    NothingNew,
    /// Its changes are already in the base (see `already_in_base`).
    Merged,
    Item(Item),
}

/// The (patch ID, commit) pairs `git patch-id` finds in a diff or in `git log -p` output; the
/// commit is all zeros for a plain diff.
fn patch_ids(git: &Git, diff: Vec<u8>) -> Vec<(String, String)> {
    let out = git.run(&["patch-id", "--stable"], Some(diff), OUTPUT);
    let text = String::from_utf8_lossy(&out.unwrap_or_default()).into_owned();
    text.lines()
        .filter_map(|line| {
            let (id, commit) = line.split_once(' ')?;
            Some((id.to_owned(), commit.to_owned()))
        })
        .collect()
}

/// Base commits read per `git log -p`, so one call's output stays well under `OUTPUT`.
const PATCH_ID_BATCH: usize = 100;

/// The patch ID of each base commit (`None`: no diff), computed once per scan. Every branch's
/// squash check searches the base commits since its fork, and those ranges overlap, so hashing
/// them per branch made the check quadratic: minutes on a repository with dozens of branches.
#[derive(Default)]
struct BasePatchIds(HashMap<String, Option<String>>);

impl BasePatchIds {
    /// Whether a non-merge commit in `fork..base` has patch ID `id`; `None` when Git fails.
    fn contains(&mut self, git: &Git, fork: &str, base: &str, id: &str) -> Option<bool> {
        let range = format!("{fork}..{base}");
        let commits = git.text(&["rev-list", "--no-merges", &range, "--"]).ok()?;
        let commits: Vec<&str> = commits.lines().collect();
        let missing: Vec<&str> = commits
            .iter()
            .copied()
            .filter(|commit| !self.0.contains_key(*commit))
            .collect();
        for batch in missing.chunks(PATCH_ID_BATCH) {
            let input = batch.join("\n") + "\n";
            let args = [
                "log",
                "--no-walk=unsorted",
                "-p",
                "--no-renames",
                "--no-color",
                "--stdin",
            ];
            let log = git.run(&args, Some(input.into_bytes()), OUTPUT).ok()?;
            let found: HashMap<String, String> = patch_ids(git, log)
                .into_iter()
                .map(|(id, commit)| (commit, id))
                .collect();
            for commit in batch {
                self.0
                    .insert((*commit).to_owned(), found.get(*commit).cloned());
            }
        }
        Some(commits.iter().any(|commit| {
            self.0
                .get(*commit)
                .is_some_and(|got| got.as_deref() == Some(id))
        }))
    }
}

/// Whether `base` and `commit` hold every one of `paths` with the same content (or both lack
/// it). A path with a line break cannot be asked about, so it counts as different.
fn same_files(git: &Git, base: &str, commit: &str, paths: &BTreeSet<String>) -> bool {
    if paths.iter().any(|path| path.contains('\n')) {
        return false;
    }
    let ask: String = paths
        .iter()
        .map(|path| format!("{base}:{path}\n{commit}:{path}\n"))
        .collect();
    let Ok(out) = git.run(
        &["cat-file", "--batch-check"],
        Some(ask.into_bytes()),
        OUTPUT,
    ) else {
        return false;
    };
    // "<oid> <type> <size>", or "<name> missing".
    let state = |line: &str| match line.strip_suffix(" missing") {
        Some(_) => "missing".to_owned(),
        None => line.to_owned(),
    };
    let text = String::from_utf8_lossy(&out);
    let lines: Vec<String> = text.lines().map(state).collect();
    lines.len() == paths.len() * 2 && lines.chunks(2).all(|pair| pair[0] == pair[1])
}

/// Whether the base already has what a branch changed, by any of:
/// - every commit has a patch-equal commit there (rebase or cherry-pick merge);
/// - the base tip holds every file the branch changed exactly as the branch has it;
/// - one base commit made the branch's whole change (squash merge), even if later commits
///   touched the same files.
///
/// A failed check says no, which only costs a possible extra warning.
fn already_in_base(
    git: &Git,
    base: &str,
    commit: &str,
    paths: &BTreeSet<String>,
    base_ids: &mut BasePatchIds,
) -> bool {
    let cherry = git.text(&["cherry", base, commit]).unwrap_or_default();
    if cherry.lines().next().is_some() && cherry.lines().all(|line| line.starts_with('-')) {
        return true;
    }
    if paths.is_empty() {
        return true;
    }
    if paths.len() <= MAX_EQUIVALENCE_PATHS && same_files(git, base, commit, paths) {
        return true;
    }
    let Ok(fork) = git.text(&["merge-base", base, commit]) else {
        return false;
    };
    let Ok(mine) = git.run(
        &["diff", "--no-renames", "--no-color", &fork, commit, "--"],
        None,
        OUTPUT,
    ) else {
        return false;
    };
    patch_ids(git, mine)
        .first()
        .is_some_and(|(id, _)| base_ids.contains(git, &fork, base, id).unwrap_or(false))
}

fn ref_item(
    git: &Git,
    base: &str,
    commit: &str,
    refs: Vec<String>,
    skip_merged: bool,
    base_ids: &mut BasePatchIds,
    output: u64,
) -> Result<Scanned> {
    let range = format!("{base}..{commit}");
    if git.text(&["rev-list", "--count", &range, "--"])? == "0" {
        return Ok(Scanned::NothingNew);
    }
    let range = format!("{base}...{commit}");
    let args = ["diff", "--name-only", "-z", "--no-renames", &range, "--"];
    let paths: BTreeSet<String> = nul_fields(&git.run(&args, None, output)?).collect();
    if skip_merged && already_in_base(git, base, commit, &paths, base_ids) {
        return Ok(Scanned::Merged);
    }
    Ok(Scanned::Item(Item {
        id: short(&refs[0]).to_owned(),
        kind: "ref",
        commit: commit.to_owned(),
        refs,
        worktree: None,
        paths,
    }))
}

fn worktree_items(
    git: &Git,
    items: &mut Vec<Item>,
    skipped: &mut Vec<Value>,
    output: u64,
    exclude: Option<&Path>,
) -> Result<()> {
    let out = git.run(&["worktree", "list", "--porcelain", "-z"], None, output)?;
    // (path, HEAD, bare, prunable)
    let mut listed: Vec<(PathBuf, String, bool, bool)> = Vec::new();
    for field in out.split(|b| *b == 0) {
        if let Some(path) = field.strip_prefix(b"worktree ") {
            let path = PathBuf::from(std::ffi::OsStr::from_bytes(path));
            listed.push((path, String::new(), false, false));
        } else if let Some(last) = listed.last_mut() {
            if let Some(head) = field.strip_prefix(b"HEAD ") {
                last.1 = lossy(head);
            }
            last.2 |= field == b"bare";
            last.3 |= field.starts_with(b"prunable");
        }
    }
    for (path, head, bare, prunable) in listed {
        // Past the cap the caller errors anyway; past the deadline every status would fail.
        if items.len() > MAX_ITEMS
            || git
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            break;
        }
        if bare {
            continue;
        }
        // Advisory scans need only other worktrees. Skip this checkout before
        // status can consume the deadline; the full collision scan passes None.
        if exclude.is_some_and(|exclude| {
            path.as_path() == exclude
                || path
                    .canonicalize()
                    .is_ok_and(|canonical| canonical == exclude)
        }) {
            continue;
        }
        let name = format!("worktree:{}", path.display());
        if prunable || !path.is_dir() {
            skipped.push(json!({"name": name, "reason": "worktree directory is missing"}));
            continue;
        }
        let inside = Git {
            exe: git.exe,
            repository: &path,
            deadline: git.deadline,
        };
        let args = [
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ];
        let paths = match inside.run(&args, None, output) {
            // Each record is "XY path"; paths are relative to the worktree root.
            Ok(out) => nul_fields(&out)
                .filter_map(|record| record.get(3..).map(str::to_owned))
                .collect::<BTreeSet<_>>(),
            Err(error) => {
                skipped.push(json!({"name": name, "reason": error.to_string()}));
                continue;
            }
        };
        if !paths.is_empty() {
            items.push(Item {
                id: name,
                kind: "worktree",
                commit: head,
                refs: Vec::new(),
                worktree: Some(path.to_string_lossy().into_owned()),
                paths,
            });
        }
    }
    Ok(())
}

/// Git's own verdict for two branch tips, or why there is none.
fn merge_verdict(git: &Git, a: &Item, b: &Item) -> Value {
    if a.kind != "ref" || b.kind != "ref" {
        return json!({"result": "not-evaluated",
            "reason": "uncommitted changes have no commit to merge"});
    }
    merge_tree(git, &a.commit, &b.commit)
}

fn merge_tree(git: &Git, a: &str, b: &str) -> Value {
    let args = [
        "merge-tree",
        "--write-tree",
        "--name-only",
        "-z",
        "--no-messages",
        "--end-of-options",
        a,
        b,
    ];
    match git.run_code(&args, None, OUTPUT, true) {
        Ok((0, _)) => json!({"result": "clean"}),
        Ok((_, out)) => {
            // First field is the merged tree ID; the rest are conflicted paths.
            let paths: BTreeSet<String> = nul_fields(&out).skip(1).collect();
            json!({"result": "conflict", "conflicted_paths_total": paths.len(),
                "conflicted_paths": paths.iter().take(MAX_SHARED_PATHS).collect::<Vec<_>>()})
        }
        Err(error) => json!({"result": "error", "reason": error.to_string()}),
    }
}

/// When the branch started: the author date of its oldest commit after `base`, which a rebase
/// keeps. `None` when Git cannot say.
fn branch_started(git: &Git, base: &str, commit: &str) -> Option<i64> {
    let range = format!("{base}..{commit}");
    let out = git
        .run(
            &["log", "--format=%at", "--end-of-options", &range],
            None,
            OUTPUT,
        )
        .ok()?;
    lossy(&out).lines().last()?.trim().parse().ok()
}

/// Past this many mutually conflicting branches the exhaustive search is not attempted.
const MAX_ORDER_BRANCHES: usize = 16;

/// Which branches can merge first and which need a new head before they merge: tips that
/// already conflict with the base, plus a minimum vertex cover of the pairwise conflicts
/// among the rest. If everything else merges first, each of those needs one new head,
/// made just before its own merge. `conflicts` are index pairs into `items`, which is
/// sorted by id. Pairwise merges are a prediction: three branches can conflict together
/// although no two of them do.
fn merge_order(git: &Git, base: &str, items: &[Item], conflicts: &[(usize, usize)]) -> Value {
    let refs: Vec<usize> = (0..items.len())
        .filter(|&i| items[i].kind == "ref")
        .collect();
    let mut base_paths = BTreeMap::new();
    for &i in &refs {
        let verdict = merge_tree(git, base, &items[i].commit);
        match verdict["result"].as_str() {
            Some("clean") => {}
            Some("conflict") => {
                base_paths.insert(i, verdict["conflicted_paths"].clone());
            }
            _ => {
                return json!({"complete": false,
                    "reason": "a merge check against the base failed"});
            }
        }
    }
    // A branch that already conflicts with the base needs a new head in any order.
    let edges: Vec<_> = conflicts
        .iter()
        .filter(|(a, b)| !base_paths.contains_key(a) && !base_paths.contains_key(b))
        .collect();
    let nodes: Vec<usize> = edges
        .iter()
        .flat_map(|&&(a, b)| [a, b])
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if nodes.len() > MAX_ORDER_BRANCHES {
        return json!({"complete": false, "reason":
            format!("more than {MAX_ORDER_BRANCHES} branches conflict with each other")});
    }
    // Ties follow the landing order rule: the branch that would land first keeps its head.
    // Locally only start times are known; open pull requests and finished Work are not.
    let facts: Vec<LandingFacts> = nodes
        .iter()
        .map(|&i| LandingFacts {
            started: branch_started(git, base, &items[i].commit),
            id: items[i].id.clone(),
            ..LandingFacts::default()
        })
        .collect();
    let mut ranked: Vec<usize> = (0..nodes.len()).collect();
    ranked.sort_by(|&a, &b| facts[a].key().cmp(&facts[b].key()));
    // A cover's weight sets the bit of an earlier-landing branch higher, so the smallest
    // weight among the smallest covers spares the branches that land first.
    let mut weight = vec![0u32; nodes.len()];
    for (rank, &n) in ranked.iter().enumerate() {
        weight[n] = 1 << (nodes.len() - 1 - rank);
    }
    let bit = |item: usize| nodes.binary_search(&item).map_or(0, |n| 1u32 << n);
    let masks: Vec<u32> = edges.iter().map(|&&(a, b)| bit(a) | bit(b)).collect();
    let weigh = |set: u32| -> u32 {
        (0..nodes.len())
            .filter(|n| set >> n & 1 == 1)
            .map(|n| weight[n])
            .sum()
    };
    let cover = (0..1u32 << nodes.len())
        .filter(|set| masks.iter().all(|edge| set & edge != 0))
        .min_by_key(|&set| (set.count_ones(), weigh(set)))
        .unwrap_or(0);
    let (mut first, mut later) = (Vec::new(), Vec::new());
    for i in refs {
        if !base_paths.contains_key(&i) && cover & bit(i) == 0 {
            first.push(&items[i].id);
            continue;
        }
        let with: Vec<_> = conflicts
            .iter()
            .filter_map(|&(a, b)| {
                if a == i {
                    Some(&items[b].id)
                } else if b == i {
                    Some(&items[a].id)
                } else {
                    None
                }
            })
            .collect();
        later.push(json!({"id": items[i].id, "conflicts_with": with,
            "base_conflicted_paths": base_paths.get(&i).cloned().unwrap_or_else(|| json!([]))}));
    }
    json!({"complete": true, "merge_first": first, "new_head_first": later})
}

/// A failed check counts as "not an ancestor", which only costs a possible extra warning.
fn is_ancestor(git: &Git, a: &str, b: &str) -> bool {
    matches!(
        git.run_code(&["merge-base", "--is-ancestor", a, b], None, 1024, true),
        Ok((0, _))
    )
}

/// Paths both items change, plus a file one adds where the other has a directory of
/// that name (Git conflicts on those even though no path is equal).
fn overlap(a: &BTreeSet<String>, b: &BTreeSet<String>) -> BTreeSet<String> {
    let mut shared = BTreeSet::new();
    for (mine, theirs) in [(a, b), (b, a)] {
        for path in mine {
            if theirs.contains(path) {
                shared.insert(path.clone());
            }
            for (i, _) in path.match_indices('/') {
                if theirs.contains(&path[..i]) {
                    shared.insert(path[..i].to_owned());
                }
            }
        }
    }
    shared
}

/// Branches already merged into the base by ancestry, recent enough for the scan. The base
/// itself and remote `HEAD` pointers are not branches.
fn merged_refs(git: &Git, base: &str, active_days: Option<u32>) -> Result<usize> {
    let args = [
        "for-each-ref",
        "--merged",
        base,
        "--format=%(objectname) %(committerdate:unix) %(refname)",
        "refs/heads",
        "refs/remotes",
    ];
    let cutoff = active_days.map(|days| {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        now.saturating_sub(u64::from(days) * 86_400)
    });
    Ok(git
        .text(&args)?
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, ' ');
            let (oid, date, name) = (fields.next()?, fields.next()?, fields.next()?);
            let branch =
                oid != base && !(name.starts_with("refs/remotes/") && name.ends_with("/HEAD"));
            (branch && cutoff.is_none_or(|cutoff| date.parse::<u64>().unwrap_or(0) >= cutoff))
                .then_some(())
        })
        .count())
}

pub fn collisions(request: &Request) -> Result<Value> {
    let git = Git {
        exe: &request.git,
        repository: &request.repository,
        deadline: request.deadline,
    };
    let version = supported_version(&request.git)?;
    let (base_name, base) = resolve_base(&git, request.base.as_deref())?;

    let mut named: Vec<(String, String)> = Vec::new();
    let mut inactive = 0;
    if request.refs.is_empty() {
        let args = [
            "for-each-ref",
            "--no-merged",
            &base,
            "--format=%(objectname) %(committerdate:unix) %(refname)",
            "refs/heads",
            "refs/remotes",
        ];
        let listing = git.text(&args)?;
        let cutoff = request.active_days.map(|days| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            now.saturating_sub(u64::from(days) * 86_400)
        });
        for line in listing.lines() {
            let mut fields = line.splitn(3, ' ');
            if let (Some(oid), Some(date), Some(name)) =
                (fields.next(), fields.next(), fields.next())
                && !(name.starts_with("refs/remotes/") && name.ends_with("/HEAD"))
            {
                if cutoff.is_some_and(|cutoff| date.parse::<u64>().unwrap_or(0) < cutoff) {
                    inactive += 1;
                } else {
                    named.push((oid.to_owned(), name.to_owned()));
                }
            }
        }
    } else {
        for name in &request.refs {
            named.push((resolve(&git, name)?, name.clone()));
        }
    }
    let mut by_commit: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (commit, name) in named {
        by_commit.entry(commit).or_default().push(name);
    }

    if by_commit.len() > MAX_ITEMS {
        return Err(Error::Limit(format!(
            "{} refs with commits beyond the base exceed {MAX_ITEMS}; narrow with --refs or --active-days",
            by_commit.len()
        )));
    }
    let (mut items, mut skipped) = (Vec::new(), Vec::new());
    let skip_merged = request.refs.is_empty() && !request.include_merged;
    // Refs the default scan leaves out because the base already has their changes.
    let mut merged = if skip_merged {
        merged_refs(&git, &base, request.active_days)?
    } else {
        0
    };
    let mut base_ids = BasePatchIds::default();
    for (commit, refs) in by_commit {
        let name = refs[0].clone();
        let count = refs.len();
        match ref_item(
            &git,
            &base,
            &commit,
            refs,
            skip_merged,
            &mut base_ids,
            OUTPUT,
        ) {
            Ok(Scanned::Item(item)) => items.push(item),
            Ok(Scanned::Merged) => merged += count,
            Ok(Scanned::NothingNew) => {}
            Err(error) => skipped.push(json!({"name": name, "reason": error.to_string()})),
        }
    }
    let past = || {
        request
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    };
    if request.worktrees && !past() {
        worktree_items(&git, &mut items, &mut skipped, OUTPUT, None)?;
    }
    items.sort_by(|a, b| a.id.cmp(&b.id));
    if items.len() > MAX_ITEMS {
        return Err(Error::Limit(format!(
            "{} in-flight items exceed {MAX_ITEMS}; narrow with --refs",
            items.len()
        )));
    }

    let items_json: Vec<Value> = items
        .iter()
        .map(|item| {
            json!({
                "id": item.id, "kind": item.kind, "commit": item.commit,
                "refs": item.refs, "worktree": item.worktree, "paths_total": item.paths.len(),
            })
        })
        .collect();
    // Everything else in the report is small and fixed; callers keep headroom for it.
    let mut bytes = json!(items_json).to_string().len() + json!(skipped).to_string().len();
    let mut truncated = None;
    let mut found = Vec::new();
    let (mut conflicts, mut failed) = (Vec::new(), false);
    'pairs: for (i, a) in items.iter().enumerate() {
        for (j, b) in items.iter().enumerate().skip(i + 1) {
            if past() {
                break 'pairs;
            }
            let shared: Vec<String> = overlap(&a.paths, &b.paths).into_iter().collect();
            if shared.is_empty() {
                continue;
            }
            // Stacked branches, and a worktree on or above a branch, are one line of work.
            let one_line = match (a.kind, b.kind) {
                ("ref", "ref") => {
                    is_ancestor(&git, &a.commit, &b.commit)
                        || is_ancestor(&git, &b.commit, &a.commit)
                }
                ("ref", _) => is_ancestor(&git, &a.commit, &b.commit),
                (_, "ref") => is_ancestor(&git, &b.commit, &a.commit),
                _ => false,
            };
            if one_line {
                continue;
            }
            let verdict = merge_verdict(&git, a, b);
            let level = if verdict["result"] == "conflict" {
                conflicts.push((i, j));
                "conflict"
            } else {
                failed |= verdict["result"] == "error";
                "same-file"
            };
            let entry = json!({
                "level": level,
                "items": [a.id, b.id],
                "shared_paths_total": shared.len(),
                "shared_paths": shared.iter().take(MAX_SHARED_PATHS).collect::<Vec<_>>(),
                "git_merge": verdict,
            });
            bytes += entry.to_string().len() + 1;
            if request.max_bytes.is_some_and(|max| bytes > max) {
                truncated = Some("output");
                break 'pairs;
            }
            found.push(entry);
        }
    }
    // Also covers a deadline hit while listing items, whose misses are in `skipped`.
    if past() {
        truncated = Some("deadline");
    }
    found.sort_by_key(|c| {
        (
            c["level"] != "conflict",
            std::cmp::Reverse(c["shared_paths_total"].as_u64()),
        )
    });
    let order = request.merge_order.then(|| {
        let reason = if truncated.is_some() {
            "the scan stopped early"
        } else if !skipped.is_empty() {
            "some refs or worktrees could not be checked"
        } else if failed {
            "a merge check between two branches failed"
        } else {
            return merge_order(&git, &base, &items, &conflicts);
        };
        json!({"complete": false, "reason": reason})
    });

    let mut report = json!({
        "profile": PROFILE,
        "git_version": version,
        "base": {"name": base_name, "commit": base},
        "active_days": request.refs.is_empty().then_some(request.active_days).flatten(),
        "inactive_refs_excluded": inactive,
        "merged_refs_excluded": merged,
        "items": items_json,
        "collisions": found,
        "truncated": truncated,
        "skipped": skipped,
        "notes": [
            "same-file means two items changed the same path; it is not proof that Git would conflict.",
            "conflict means git merge-tree reported a conflict between two branch tips; uncommitted changes are never evaluated for conflicts.",
            "Only branches and worktrees visible to this repository are checked; clones, branches or uncommitted work elsewhere are invisible.",
        ],
    });
    if let Some(order) = order {
        report["merge_order"] = order;
    }
    Ok(report)
}

pub const HISTORY_PROFILE: &str = "agentscm-git-collisions-history/v1";

/// Two changes to one file by different authors are an overlap when their author dates are at
/// most this many hours apart.
pub const HISTORY_WINDOW_HOURS: i64 = 72;

#[derive(Clone, Debug)]
pub struct HistoryRequest {
    /// Absolute path of the Git executable.
    pub git: PathBuf,
    /// A working directory of the repository.
    pub repository: PathBuf,
    pub base: Option<String>,
    /// Read the commits that reached the base in this many days, by committer date.
    pub days: u32,
    /// Also repeat the period's merges with `merge-tree` and add `estimate`.
    pub estimate: bool,
}

/// Merges repeated with `merge-tree` per `--estimate` run, newest first, so a busy repository
/// stays quick.
pub const MAX_REPLAYS: usize = 200;
/// An author landing more than this many commits a month is counted as automation or agent
/// throughput: its conflicts are counted but given no person-time.
pub const HIGH_VOLUME_PER_MONTH: usize = 50;

/// One non-merge commit of `git log -z --name-only --format=%x00%aE%x00%aN%x00%at%x00%s`: an
/// empty field starts a commit, then come its author email, name, date and subject, then its
/// paths.
struct Landed {
    author: String,
    name: String,
    at: i64,
    subject: String,
    paths: Vec<String>,
}

fn parse_history(log: &[u8]) -> Result<Vec<Landed>> {
    let mut commits: Vec<Landed> = Vec::new();
    let mut fields = log.split(|byte| *byte == 0);
    while let Some(field) = fields.next() {
        if field.is_empty() {
            // The output ends with one empty field after the last path.
            let Some(author) = fields.next() else { break };
            let (Some(name), Some(at), Some(subject)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(Error::Invalid(
                    "git log printed a short commit record".into(),
                ));
            };
            let at = lossy(at)
                .parse()
                .map_err(|_| Error::Invalid("git log printed a commit without a date".into()))?;
            commits.push(Landed {
                author: lossy(author).to_lowercase(),
                name: lossy(name).to_lowercase(),
                at,
                subject: lossy(subject),
                paths: Vec::new(),
            });
        } else if let Some(commit) = commits.last_mut() {
            // Git writes a newline between a commit's header and its first path.
            let path = if commit.paths.is_empty() {
                field.strip_prefix(b"\n").unwrap_or(field)
            } else {
                field
            };
            commit.paths.push(lossy(path));
        } else {
            return Err(Error::Invalid(
                "git log printed a path before any commit".into(),
            ));
        }
    }
    Ok(commits)
}

/// A bot or automation account: `[bot]`, or a name or email that ends
/// in `-bot` or `_bot`. Both arrive lowercased.
fn is_bot(name: &str, email: &str) -> bool {
    let local = email.split('@').next().unwrap_or(email);
    [name, local]
        .iter()
        .any(|s| s.contains("[bot]") || s.ends_with("-bot") || s.ends_with("_bot"))
}

/// Lockfiles and changelogs: nearly every change touches them and
/// nobody untangles them by hand.
fn is_noise_path(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    matches!(
        file,
        "Cargo.lock" | "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock"
    ) || file.to_ascii_uppercase().starts_with("CHANGELOG")
}

/// Who stands behind one side of a merge's conflict: the authors, other than bots, of that
/// side's commits to the conflicted files.
fn side_authors(git: &Git, range: &str, files: &[String]) -> Result<BTreeSet<String>> {
    let mut args = vec![
        "log",
        "-z",
        "--no-merges",
        "--format=%aE%x00%aN",
        "--end-of-options",
        range,
        "--",
    ];
    args.extend(files.iter().map(String::as_str));
    let out = git.run(&args, None, OUTPUT)?;
    let fields: Vec<String> = nul_fields(&out).map(|f| f.trim().to_lowercase()).collect();
    Ok(fields
        .chunks(2)
        .filter(|f| f.len() == 2 && !is_bot(&f[1], &f[0]))
        .map(|f| f[0].clone())
        .collect())
}

/// Repeats the newest merges (at most `MAX_REPLAYS`) that reached the base in the period with
/// `git merge-tree` on their two parents: the merge someone really made. A merge that conflicted
/// in anything but lockfiles and changelogs is one untangling, between different authors when the
/// two sides' commits to the conflicted files have different authors.
fn merges(git: &Git, since: &str, base: &str, high_volume: &BTreeSet<&str>) -> Result<Tally> {
    let out = git.run(
        &[
            "log",
            "--merges",
            "--format=%P",
            since,
            "--end-of-options",
            base,
        ],
        None,
        OUTPUT,
    )?;
    let parents: Vec<Vec<String>> = lossy(&out)
        .lines()
        .map(|line| line.split_whitespace().map(str::to_owned).collect())
        .collect();
    let mut t = Tally {
        merges: parents.len(),
        ..Tally::default()
    };
    for p in parents.iter().take(MAX_REPLAYS) {
        let [ours, theirs] = p.as_slice() else {
            t.unknown += 1;
            continue;
        };
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            "--no-messages",
            "--end-of-options",
            ours.as_str(),
            theirs.as_str(),
        ];
        let files: Vec<String> = match git.run_code(&args, None, OUTPUT, true) {
            Ok((0, _)) => Vec::new(),
            Ok((1, out)) => nul_fields(&out)
                .skip(1)
                .filter(|path| !is_noise_path(path))
                .collect(),
            _ => {
                t.unknown += 1;
                continue;
            }
        };
        if files.is_empty() {
            t.clean += 1;
            continue;
        }
        let sides = side_authors(git, &format!("{theirs}..{ours}"), &files)
            .and_then(|a| side_authors(git, &format!("{ours}..{theirs}"), &files).map(|b| (a, b)));
        // A lookup that fails (too much output, say) leaves this merge unchecked, not the run.
        let Ok((mut authors, theirs_side)) = sides else {
            t.unknown += 1;
            continue;
        };
        // Different people only when no author is on both sides: someone who also touched a
        // conflicted file elsewhere must not turn one author's own conflict into a priced one.
        let different = authors.is_disjoint(&theirs_side);
        let automated = authors.is_empty() || theirs_side.is_empty();
        authors.extend(theirs_side);
        // A side with no person found (bots only, or a file renamed there) is not the same author.
        if !different && !automated {
            t.same_author += 1;
        } else if automated || authors.iter().any(|a| high_volume.contains(a.as_str())) {
            t.high_volume += 1;
        } else {
            t.conflicts += 1;
        }
    }
    Ok(t)
}

/// Counts past overlaps from this repository's own history, by top directory: a change to a file
/// that a different author also changed within `HISTORY_WINDOW_HOURS` before it. Reads non-merge
/// commits reachable from the base and committed in the period, leaving out bot accounts,
/// lockfiles and changelogs. Runs only `git log` and `rev-parse`, so it needs no network and no
/// Hub and writes nothing; with `estimate` it also runs `merge-tree`, which adds unreferenced
/// objects. The count is a lower bound (see the report's `notes`).
pub fn history(request: &HistoryRequest) -> Result<Value> {
    let git = Git {
        exe: &request.git,
        repository: &request.repository,
        deadline: None,
    };
    let version = supported_version(&request.git)?;
    let (base_name, base) = resolve_base(&git, request.base.as_deref())?;
    let since = format!("--since={}.days.ago", request.days);
    let args = [
        "log",
        "-z",
        "--no-merges",
        "--no-renames",
        "--name-only",
        "--format=%x00%aE%x00%aN%x00%at%x00%s",
        &since,
        "--end-of-options",
        &base,
    ];
    let mut commits = parse_history(&git.run(&args, None, OUTPUT)?)?;
    let shallow = git.text(&["rev-parse", "--is-shallow-repository"])? == "true";
    let before = commits.len();
    commits.retain(|c| !is_bot(&c.name, &c.author));
    let bot_commits = before - commits.len();
    let mut noise_paths = 0;
    for commit in &mut commits {
        let before = commit.paths.len();
        commit.paths.retain(|path| !is_noise_path(path));
        noise_paths += before - commit.paths.len();
    }
    let reverts = commits
        .iter()
        .filter(|c| c.subject.starts_with("Revert \""))
        .count();
    let mut per_author: BTreeMap<&str, usize> = BTreeMap::new();
    for commit in &commits {
        *per_author.entry(commit.author.as_str()).or_default() += 1;
    }
    let days = request.days.max(1) as usize;
    let high_volume: BTreeSet<&str> = per_author
        .iter()
        .filter(|(_, n)| **n * 30 > HIGH_VOLUME_PER_MONTH * days)
        .map(|(author, _)| *author)
        .collect();

    let mut changes: Vec<(i64, &str, &str)> = commits
        .iter()
        .flat_map(|c| {
            c.paths
                .iter()
                .map(|path| (c.at, c.author.as_str(), path.as_str()))
        })
        .collect();
    changes.sort_by_key(|change| change.0);
    // Per file: who changed it last and when, and the latest change by anyone else.
    let mut last: HashMap<&str, (&str, i64, Option<i64>)> = HashMap::new();
    let mut directories: BTreeMap<&str, (usize, BTreeSet<&str>)> = BTreeMap::new();
    for (at, author, path) in changes {
        let earlier = last.get(path).copied();
        let by_another = earlier.and_then(
            |(who, when, other)| {
                if who == author { other } else { Some(when) }
            },
        );
        if by_another.is_some_and(|when| at - when <= HISTORY_WINDOW_HOURS * 3600) {
            let directory = path.split_once('/').map_or("(root)", |(top, _)| top);
            let entry = directories.entry(directory).or_default();
            entry.0 += 1;
            entry.1.insert(path);
        }
        last.insert(path, (author, at, by_another));
    }
    let mut listed: Vec<(&str, usize, usize)> = directories
        .iter()
        .map(|(directory, (overlaps, files))| (*directory, *overlaps, files.len()))
        .collect();
    listed.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let mut notes = vec![
        format!(
            "An overlap is a change to a file that a different author also changed in the {HISTORY_WINDOW_HOURS} hours before it, by author date."
        ),
        "Lower bound: a squash or rebase merge records when a change landed, not how long it was in flight, so work that overlapped before it landed is not counted.".to_owned(),
        "Authors are told apart by email, so several agents that commit as one person count as one author. Merge commits and work that never reached the base are not read.".to_owned(),
    ];
    if bot_commits + noise_paths > 0 {
        notes.push(format!(
            "Left out {bot_commits} bot commits and {noise_paths} lockfile or changelog changes."
        ));
    }
    if shallow {
        notes.push("This clone is shallow: history outside it was not read.".to_owned());
    }
    let mut report = json!({
        "profile": HISTORY_PROFILE,
        "git_version": version,
        "base": {"name": base_name, "commit": base},
        "days": request.days,
        "window_hours": HISTORY_WINDOW_HOURS,
        "commits": commits.len(),
        "authors": per_author.len(),
        "overlaps": listed.iter().map(|entry| entry.1).sum::<usize>(),
        "files": listed.iter().map(|entry| entry.2).sum::<usize>(),
        "directories": listed
            .iter()
            .map(|(directory, overlaps, files)| {
                json!({"directory": directory, "overlaps": overlaps, "files": files})
            })
            .collect::<Vec<_>>(),
        "bot_commits_excluded": bot_commits,
        "noise_paths_excluded": noise_paths,
        "reverts": reverts,
        "high_volume_authors": high_volume.len(),
        "lower_bound": true,
        "shallow": shallow,
        "notes": notes,
    });
    if request.estimate {
        report["estimate"] = estimate(&merges(&git, &since, &base, &high_volume)?);
    }
    Ok(report)
}

#[derive(Default)]
struct Tally {
    merges: usize,
    clean: usize,
    conflicts: usize,
    high_volume: usize,
    same_author: usize,
    unknown: usize,
}

/// The savings estimate. Only a merge that conflicted between different people is given time,
/// at the low `COLLIDED_MINUTES` guess; everything else is counted with no time claimed.
fn estimate(t: &Tally) -> Value {
    use crate::savings_guesses::{ASSUMED_RATE_USD_PER_HOUR, COLLIDED_MINUTES, modest_minutes};
    let exact = t.conflicts as u64 * COLLIDED_MINUTES;
    let minutes = modest_minutes(exact);
    json!({
        "merges": t.merges,
        "merges_checked": t.clean + t.conflicts + t.high_volume + t.same_author + t.unknown,
        "check_limit": MAX_REPLAYS,
        "clean": t.clean,
        "conflicts": t.conflicts,
        "conflicts_high_volume": t.high_volume,
        "conflicts_same_author": t.same_author,
        "unknown": t.unknown,
        "minutes_each": COLLIDED_MINUTES,
        "minutes_exact": exact,
        "minutes": minutes,
        "rate_usd_per_hour": ASSUMED_RATE_USD_PER_HOUR,
        "capacity_usd": minutes * ASSUMED_RATE_USD_PER_HOUR / 60,
    })
}

/// A deliberately incomplete observation for command hooks. It never fetches. When `HEAD` has
/// commits beyond the base it runs `merge-tree` against peer branches that change the same
/// paths (#768). Exact commits describe the observation, not current refs.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvisorySnapshot {
    pub base_name: String,
    pub base_commit: String,
    pub head: String,
    pub observed_at: u64,
    pub peers: Vec<AdvisoryPeer>,
    pub incomplete: bool,
    /// When `HEAD`'s own commits started, for the landing order; set only when it has some.
    #[serde(default)]
    pub head_started: Option<i64>,
    /// `HEAD`'s branch name, the landing order's tie-break; `None` when detached.
    #[serde(default)]
    pub head_branch: Option<String>,
    /// `HEAD`'s own commits conflict with the base, so no peer was checked for a conflict.
    #[serde(default)]
    pub head_conflicts_with_base: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvisoryPeer {
    /// Exact unique merge base used to select a branch's changed paths.
    pub fork: Option<String>,
    pub name: String,
    pub commit: String,
    pub kind: String,
    pub paths: BTreeSet<String>,
    /// Git's `merge-tree` reported a conflict between this branch and `HEAD`.
    #[serde(default)]
    pub conflict: bool,
    /// When this branch started, read only for a conflicting branch.
    #[serde(default)]
    pub started: Option<i64>,
    /// Its branch name without a remote's prefix, read only for a conflicting branch, so two
    /// checkouts break a tie alike.
    #[serde(default)]
    pub branch: Option<String>,
}

/// These limits also bound cache parsing and first-edit lookup.
pub const ADVISORY_BYTES: usize = 256 * 1024;
const ADVISORY_ITEMS: usize = 40;

/// Hook paths are UTF-8, relative, normalized and free of display controls. Reject
/// lossy Git names here rather than confusing two distinct paths in an advisory.
pub fn advisory_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.contains('\\')
        && !path.chars().any(|c| c.is_control() || c == '\u{fffd}')
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

impl AdvisorySnapshot {
    /// A cache is only a bounded historical observation. There is no negative
    /// assurance: unseen branches, later commits and later dirty work are unknown.
    pub fn valid(&self, now: u64) -> bool {
        let oid = |value: &str| {
            matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
        };
        self.observed_at <= now
            && now - self.observed_at <= 4 * 60 * 60
            && oid(&self.base_commit)
            && oid(&self.head)
            && matches!(self.base_name.as_str(), "origin/HEAD" | "main")
            && self.peers.len() <= ADVISORY_ITEMS
            && self.peers.iter().all(|peer| {
                oid(&peer.commit)
                    && match peer.kind.as_str() {
                        "ref" => peer.fork.as_deref().is_some_and(oid),
                        "worktree" => peer.fork.is_none(),
                        _ => false,
                    }
                    && peer.name.len() <= 1024
                    && peer.paths.iter().all(|path| advisory_path(path))
            })
    }

    /// One line per peer branch Git reported as conflicting with `HEAD`, at most three, then a
    /// count of the rest: which lands first by the landing order and what the other does. Local
    /// facts are start times only, so the line says an open pull request or finished Work would
    /// come first. An unknown start, or a tie with a detached `HEAD`, gives the conflict without
    /// an order rather than a guess.
    pub fn landing_lines(&self) -> Vec<String> {
        if self.head_conflicts_with_base {
            return vec![format!(
                "AgentSCM landing order: this checkout's HEAD {} conflicts with the base {} {}, \
                 so other branches were not checked for conflicts with it (observation at Unix \
                 {}). Edits remain allowed.",
                self.head, self.base_name, self.base_commit, self.observed_at
            )];
        }
        let conflicts: Vec<&AdvisoryPeer> =
            self.peers.iter().filter(|peer| peer.conflict).collect();
        let mut lines: Vec<String> = conflicts
            .iter()
            .take(3)
            .map(|peer| {
                let name = crate::third_party::ThirdPartyText::name(&peer.name, 120);
                let mine = LandingFacts {
                    started: self.head_started,
                    id: self.head_branch.clone().unwrap_or_default(),
                    ..LandingFacts::default()
                };
                let theirs = LandingFacts {
                    started: peer.started,
                    id: peer.branch.clone().unwrap_or_else(|| peer.name.clone()),
                    ..LandingFacts::default()
                };
                let (first, _, why) = mine.first(&theirs);
                let tied = mine.started == theirs.started;
                let order = if mine.started.is_none() || theirs.started.is_none() {
                    "No landing order: a start time is unknown".to_owned()
                } else if tied && self.head_branch.is_none() {
                    "No landing order: the start times tie and HEAD is detached".to_owned()
                } else if std::ptr::eq(first, &mine) {
                    format!(
                        "This branch should land first ({why}); {name} should rebase or merge \
                         the base after it lands, rather than both repairing"
                    )
                } else {
                    format!(
                        "{name} should land first ({why}); rebase or merge the base after it \
                         lands, rather than both repairing"
                    )
                };
                format!(
                    "AgentSCM landing order: Git reports a merge conflict between this \
                     checkout's HEAD {} and {name} [ref {}] (observation at Unix {}). {order}. \
                     Only start times are known here; an open pull request or finished Work on \
                     either side lands first. Edits remain allowed.",
                    self.head, peer.commit, self.observed_at,
                )
            })
            .collect();
        if conflicts.len() > 3 {
            lines.push(format!(
                "AgentSCM landing order: {} more branches conflict with HEAD; run `agentscm \
                 collisions --merge-order` for all of them.",
                conflicts.len() - 3
            ));
        }
        lines
    }

    pub fn touching(&self, path: &str) -> Vec<&AdvisoryPeer> {
        if !advisory_path(path) {
            return Vec::new();
        }
        let mine = BTreeSet::from([path.to_owned()]);
        self.peers
            .iter()
            .filter(|peer| !overlap(&mine, &peer.paths).is_empty())
            .take(3)
            .collect()
    }
}

/// Whether Git proves `HEAD` and the peer branch `item` conflict with each other, `None` when
/// Git could not say. A peer that already conflicts with the base, or whose changes the base
/// already has (say by squash), proves nothing about the pair.
fn prove_conflict(
    git: &Git,
    base: &str,
    head: &str,
    item: &Item,
    ids: &mut BasePatchIds,
) -> Option<bool> {
    match merge_tree(git, base, &item.commit)["result"].as_str() {
        Some("clean") => {}
        Some("conflict") => return Some(false),
        _ => return None,
    }
    match merge_tree(git, head, &item.commit)["result"].as_str() {
        Some("conflict") => {
            let landed = already_in_base(git, base, &item.commit, &item.paths, ids);
            // A squash check cut off by the deadline says nothing either way.
            let cut_off = git
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline);
            (landed || !cut_off).then_some(!landed)
        }
        Some("clean") => Some(false),
        _ => None,
    }
}

/// Bounded session-start variant of the existing detector. It compares future edit paths with
/// each peer's changed paths, and runs `merge-tree` only between `HEAD`'s own commits and peer
/// branches that change the same paths, to prove a conflict for the landing order.
pub fn advisory_snapshot(
    git_path: &Path,
    repository: &Path,
    deadline: Instant,
) -> Result<AdvisorySnapshot> {
    let git = Git {
        exe: git_path,
        repository,
        deadline: Some(deadline),
    };
    let version = git.text(&["--version"])?;
    if parse_version(&version).is_none_or(|found| found < MIN_GIT) {
        return Err(Error::Invalid("Git 2.43 or newer is required".into()));
    }
    let head = resolve(&git, "HEAD")?;
    let (base_name, base_commit) = if let Ok(base) = resolve(&git, "origin/HEAD") {
        ("origin/HEAD".to_owned(), base)
    } else {
        let main = resolve(&git, "main")?;
        if resolve(&git, "master").is_ok_and(|master| master != main) {
            return Err(Error::Invalid(
                "ambiguous default base; configure origin/HEAD".into(),
            ));
        }
        ("main".to_owned(), main)
    };
    let repository = repository.canonicalize()?;
    let mut items = Vec::new();
    let mut skipped = Vec::new();
    let mut incomplete = false;
    // A proven conflict needs this checkout's own commits; uncommitted edits have none.
    let own = head != base_commit && !is_ancestor(&git, &head, &base_commit);
    let (mut head_started, mut head_branch, mut remotes) = (None, None, String::new());
    let mut mine = BTreeSet::new();
    // A HEAD that already conflicts with the base conflicts with fresher peers too: no order.
    let (mut prove, mut head_conflicts_with_base) = (false, false);
    if own {
        head_started = branch_started(&git, &base_commit, &head);
        head_branch = git
            .text(&["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok()
            .filter(|name| !name.is_empty());
        remotes = git.text(&["remote"]).unwrap_or_default();
        let range = format!("{base_commit}...{head}");
        let args = [
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--end-of-options",
            &range,
        ];
        match git.run(&args, None, ADVISORY_BYTES as u64) {
            Ok(out) => mine = nul_fields(&out).collect(),
            Err(_) => incomplete = true,
        }
        match merge_tree(&git, &base_commit, &head)["result"].as_str() {
            Some("clean") => prove = !mine.is_empty(),
            Some("conflict") => head_conflicts_with_base = true,
            _ => incomplete = true,
        }
    }
    // A remote ref names its branch after the remote's prefix.
    let branch = |name: &str| {
        remotes
            .lines()
            .find_map(|remote| name.strip_prefix(remote)?.strip_prefix('/'))
            .unwrap_or(name)
            .to_owned()
    };
    // Dirty linked worktrees are the strongest local signal, so they are scanned first and kept
    // first. When a conflict can be proven, branches go first instead, with half the time.
    let scan_worktrees = |items: &mut Vec<Item>, skipped: &mut Vec<Value>| {
        worktree_items(
            &git,
            items,
            skipped,
            ADVISORY_BYTES as u64,
            Some(&repository),
        )
        .is_err()
    };
    if !prove {
        incomplete |= scan_worktrees(&mut items, &mut skipped);
    }
    let refs_deadline = if prove {
        let now = Instant::now();
        now + deadline.saturating_duration_since(now) / 2
    } else {
        deadline
    };
    let listing = git.run(
        &[
            "for-each-ref",
            "--sort=refname",
            "--sort=-committerdate",
            "--count=41",
            "--no-merged",
            &base_commit,
            "--format=%(objectname) %(refname)",
            "refs/heads",
            "refs/remotes",
        ],
        None,
        ADVISORY_BYTES as u64,
    );
    let mut named: Vec<(String, Vec<String>)> = Vec::new();
    let mut positions = HashMap::new();
    match listing {
        Ok(listing) => {
            let listing = lossy(&listing);
            incomplete |= listing.lines().count() > ADVISORY_ITEMS;
            for line in listing.lines().take(ADVISORY_ITEMS) {
                if let Some((commit, name)) = line.split_once(' ')
                    && !(name.starts_with("refs/remotes/") && name.ends_with("/HEAD"))
                {
                    if let Some(&index) = positions.get(commit) {
                        let (_, refs): &mut (String, Vec<String>) = &mut named[index];
                        refs.push(name.to_owned());
                    } else {
                        positions.insert(commit.to_owned(), named.len());
                        named.push((commit.to_owned(), vec![name.to_owned()]));
                    }
                }
            }
        }
        Err(_) => incomplete = true,
    }
    let mut ids = BasePatchIds::default();
    let mut forks = BTreeMap::new();
    // Proven conflicts by peer commit: when that branch started, and its branch name.
    let mut proofs: HashMap<String, (Option<i64>, String)> = HashMap::new();
    // Each Git call of the branch scan stops at its share of the time.
    let refs_git = Git {
        exe: git.exe,
        repository: git.repository,
        deadline: Some(refs_deadline),
    };
    for (commit, refs) in named {
        if items.len() >= ADVISORY_ITEMS || Instant::now() >= refs_deadline {
            incomplete = true;
            break;
        }
        let git = &refs_git;
        // A peer already contained in this checkout cannot introduce new work.
        if is_ancestor(git, &commit, &head) {
            continue;
        }
        let fork = match git.text(&["merge-base", "--all", &base_commit, &commit]) {
            Ok(fork) if fork.lines().count() == 1 => fork,
            _ => {
                incomplete = true;
                continue;
            }
        };
        forks.insert(commit.clone(), fork.clone());
        match ref_item(
            git,
            &fork,
            &commit,
            refs,
            false,
            &mut ids,
            ADVISORY_BYTES as u64,
        ) {
            Ok(Scanned::Item(item)) => {
                if prove && !overlap(&mine, &item.paths).is_empty() {
                    let peer_branch = branch(&item.id);
                    let seen = proofs.values().any(|(_, b)| *b == peer_branch);
                    // This checkout's own pushed copy is the same work, not a peer, and one
                    // branch seen as a local and a remote ref is checked once.
                    if head_branch.as_deref() != Some(peer_branch.as_str()) && !seen {
                        match prove_conflict(git, &base_commit, &head, &item, &mut ids) {
                            Some(true) => {
                                let started = branch_started(git, &base_commit, &item.commit);
                                incomplete |= started.is_none();
                                proofs.insert(item.commit.clone(), (started, peer_branch));
                            }
                            Some(false) => {}
                            None => incomplete = true,
                        }
                    }
                }
                items.push(item);
            }
            Ok(_) => {}
            Err(_) => incomplete = true,
        }
    }
    if prove {
        incomplete |= scan_worktrees(&mut items, &mut skipped);
    }
    // Worktrees first, as they were scanned when nothing is proven.
    items.sort_by_key(|item| item.kind != "worktree");
    incomplete |= !skipped.is_empty() || Instant::now() >= deadline;
    let mut peers = Vec::new();
    for item in items {
        if peers.len() >= ADVISORY_ITEMS {
            incomplete = true;
            break;
        }
        if !item.paths.iter().all(|path| advisory_path(path)) {
            incomplete = true;
        }
        // A dirty worktree on the same tip is not the branch: the proof stays with the ref.
        let proof = (item.kind == "ref")
            .then(|| proofs.remove(&item.commit))
            .flatten();
        let peer = AdvisoryPeer {
            fork: (item.kind == "ref").then(|| forks[&item.commit].clone()),
            name: item.id,
            commit: item.commit,
            kind: item.kind.to_owned(),
            paths: item
                .paths
                .into_iter()
                .filter(|path| advisory_path(path))
                .collect(),
            conflict: proof.is_some(),
            started: proof.as_ref().and_then(|(started, _)| *started),
            branch: proof.map(|(_, branch)| branch),
        };
        peers.push(peer);
        if serde_json::to_vec(&peers)?.len() > ADVISORY_BYTES / 2 {
            peers.pop();
            incomplete = true;
            break;
        }
    }
    Ok(AdvisorySnapshot {
        head_started,
        head_branch,
        head_conflicts_with_base,
        base_name,
        base_commit,
        head,
        observed_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs()),
        peers,
        incomplete,
    })
}

/// Those of `paths` (repository-relative files) that Git reports as unmerged in the checkout at
/// `repository`: a merge, rebase, cherry-pick, revert or stash apply stopped on them with a
/// conflict, and they are not yet marked resolved. Paths are matched exactly.
pub fn unmerged_paths(
    git_path: &Path,
    repository: &Path,
    paths: &[&str],
    deadline: Instant,
) -> Result<Vec<String>> {
    let git = Git {
        exe: git_path,
        repository,
        deadline: Some(deadline),
    };
    let mut args = vec!["ls-files", "--unmerged", "-z", "--"];
    args.extend(paths);
    // One `<mode> <object> <stage>\t<path>` record for each stage of each unmerged path.
    let listed = git.run(&args, None, ADVISORY_BYTES as u64)?;
    let unmerged: BTreeSet<&[u8]> = listed
        .split(|byte| *byte == 0)
        .filter_map(|record| record.splitn(2, |byte| *byte == b'\t').nth(1))
        .collect();
    Ok(paths
        .iter()
        .filter(|path| unmerged.contains(path.as_bytes()))
        .map(|path| (*path).to_owned())
        .collect())
}

/// At most this many changed entries in one working-tree snapshot. Past it the snapshot is an
/// error: a truncated list could hide a change, and a checkout this dirty is not one a shell
/// call's edits can be attributed in anyway.
pub const WORKTREE_ENTRIES: usize = 2_000;
/// Output budget for `git status` and the commit diffs: room for every entry at the path limit.
const WORKTREE_BYTES: u64 = 4 * 1024 * 1024;

/// One path that `git status` reported: its two-letter porcelain status, and the file's size and
/// modification time (nanoseconds since the Unix epoch) when it exists on disk, so that a second
/// write to an already-dirty file still shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeEntry {
    pub status: String,
    pub size: Option<u64>,
    pub mtime_ns: Option<i64>,
}

/// A bounded, deterministic picture of a checkout: its `HEAD` and every path that differs from it
/// (modified, added, deleted or untracked; `.git/` is never listed, and neither are files that
/// Git ignores, by the repository's rules or, when [`worktree_state`] is given it, the user's
/// global excludes file). An untracked nested repository or linked worktree is one entry, its path
/// ending in `/`, so changes inside it, and inside a submodule, are not observed. Two of these
/// taken around a shell call are compared with [`changed_during`]. Stored between hook
/// processes, so decode it strictly and call [`WorktreeState::valid`] on what was read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeState {
    /// The commit `HEAD` names; `None` on an unborn branch.
    pub head: Option<String>,
    pub entries: BTreeMap<String, WorktreeEntry>,
}

/// What the checkout at `repository` holds of `revision`, a commit a holder pushed: not there
/// (`cat-file -e`), there but outside `HEAD` (`merge-base --is-ancestor`), or in `HEAD`. Any
/// other Git failure, or running out of time, is `Unavailable`; none of it changes the checkout.
pub fn pickup(
    git_path: &Path,
    repository: &Path,
    revision: &str,
    deadline: Instant,
) -> PickupState {
    if !is_oid(revision) {
        return PickupState::Unavailable;
    }
    let git = Git {
        exe: git_path,
        repository,
        deadline: Some(deadline),
    };
    match git.run_code(&["cat-file", "-e", revision], None, 1024, true) {
        Ok((0, _)) => {}
        Ok(_) => return PickupState::MissingObject,
        Err(_) => return PickupState::Unavailable,
    }
    match git.run_code(
        &["merge-base", "--is-ancestor", revision, "HEAD"],
        None,
        1024,
        true,
    ) {
        Ok((0, _)) => PickupState::Observed,
        Ok(_) => PickupState::NotIncorporated,
        Err(_) => PickupState::Unavailable,
    }
}

fn is_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn in_git_dir(path: &str) -> bool {
    path == ".git" || path.starts_with(".git/")
}

impl WorktreeState {
    pub fn valid(&self) -> bool {
        self.head.as_deref().is_none_or(is_oid)
            && self.entries.len() <= WORKTREE_ENTRIES
            && self.entries.iter().all(|(path, entry)| {
                let plain = path.strip_suffix('/').unwrap_or(path);
                advisory_path(plain)
                    && !in_git_dir(plain)
                    && entry.status.len() == 2
                    && entry.status.bytes().all(|b| b" MADRCUT?".contains(&b))
            })
    }
}

/// The paths that changed between two snapshots, sorted, without duplicates, relative to the
/// repository root.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observed {
    pub paths: Vec<String>,
    /// More than [`OBSERVED_PATHS`] changed; `paths` holds the first ones in path order.
    pub truncated: bool,
}

fn worktree_git<'a>(git_path: &'a Path, repository: &'a Path, deadline: Instant) -> Git<'a> {
    Git {
        exe: git_path,
        repository,
        deadline: Some(deadline),
    }
}

fn utf8_path(bytes: &[u8]) -> Result<String> {
    let path = std::str::from_utf8(bytes)
        .map_err(|_| Error::Invalid("git reported a path that is not UTF-8".into()))?;
    if !advisory_path(path) {
        return Err(Error::Invalid(format!("git reported an odd path {path:?}")));
    }
    Ok(path.to_owned())
}

/// A status record's path. An untracked nested repository or linked worktree is printed with a
/// trailing `/`, which is kept as the marker of a directory entry.
fn status_path(bytes: &[u8]) -> Result<String> {
    match bytes.strip_suffix(b"/") {
        Some(plain) => Ok(format!("{}/", utf8_path(plain)?)),
        None => utf8_path(bytes),
    }
}

/// Size and modification time (ns since the epoch) of an entry; none when it cannot be read, for
/// instance because it was removed or replaced while the snapshot ran.
fn entry_metadata(path: &Path) -> (Option<u64>, Option<i64>) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (None, None);
    };
    let nanos = meta
        .modified()
        .ok()
        .map(|time| match time.duration_since(UNIX_EPOCH) {
            Ok(after) => i128::try_from(after.as_nanos()).unwrap_or(i128::MAX),
            Err(before) => -i128::try_from(before.duration().as_nanos()).unwrap_or(0),
        });
    (
        Some(meta.len()),
        nanos.map(|nanos| i64::try_from(nanos).unwrap_or(i64::MAX)),
    )
}

/// The excludes file Git would use in `repository`, for [`worktree_state`]: the effective
/// `core.excludesFile` read in `repository` with the user's own environment, inside `deadline`,
/// so a repository's own setting wins over the user's global one, as it does for Git. Without a
/// setting, the default `$XDG_CONFIG_HOME/git/ignore` or `$HOME/.config/git/ignore`. `Ok(None)` is a confirmed absence: Git reported no setting and there is no
/// default file, or the configured file does not exist (Git ignores a missing excludes file).
/// Anything that leaves the setting unknown (a timeout, Git not starting, an exit status other
/// than "not set", output that is unreadable, too long, not UTF-8 or not an absolute path) is an
/// error: the caller must not snapshot without the user's excludes then, as that could list
/// files the user keeps out of Git on purpose.
pub fn global_excludes_file(
    git_path: &Path,
    repository: &Path,
    deadline: Instant,
) -> Result<Option<PathBuf>> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(git_path)
        .args(["config", "--type=path", "--get", "core.excludesFile"])
        .current_dir(repository)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Error::Invalid("git config did not start".into()))?;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::Invalid("git config timed out".into()));
            }
        }
    };
    let mut out = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout
            .take(EXCLUDES_VALUE_BYTES + 1)
            .read_to_end(&mut out)
            .map_err(|_| Error::Invalid("git config output was unreadable".into()))?;
    }
    match classify_excludes(status.code(), &out)? {
        Some(path) => Ok(path),
        None => Ok(default_excludes(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )),
    }
}

const EXCLUDES_VALUE_BYTES: u64 = 4096;

/// What `git config --get core.excludesFile` said: `None` when nothing is set (exit status 1, so
/// the default applies), `Some(None)` for a configured file that is empty or missing, `Some(file)`
/// for a usable one, and an error for anything else.
fn classify_excludes(code: Option<i32>, out: &[u8]) -> Result<Option<Option<PathBuf>>> {
    match code {
        Some(1) => Ok(None),
        Some(0) => {
            if out.len() as u64 > EXCLUDES_VALUE_BYTES {
                return Err(Error::Invalid("core.excludesFile is too long".into()));
            }
            let text = std::str::from_utf8(out)
                .map_err(|_| Error::Invalid("core.excludesFile is not UTF-8".into()))?
                .trim_end_matches('\n');
            if text.is_empty() {
                return Ok(Some(None));
            }
            let path = PathBuf::from(text);
            if !path.is_absolute() {
                return Err(Error::Invalid("core.excludesFile is not absolute".into()));
            }
            Ok(Some(path.is_file().then_some(path)))
        }
        _ => Err(Error::Invalid("git config failed".into())),
    }
}

/// Git's default global excludes file, when it exists.
fn default_excludes(
    xdg: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let base = match xdg.filter(|value| !value.is_empty()) {
        Some(xdg) => PathBuf::from(xdg),
        None => Path::new(home.filter(|value| !value.is_empty())?).join(".config"),
    };
    let path = base.join("git").join("ignore");
    (path.is_absolute() && path.is_file()).then_some(path)
}

/// Snapshots the checkout at `repository`. Any Git failure, a passed `deadline`, output over the
/// budget, more than [`WORKTREE_ENTRIES`] entries or a path that is not plain UTF-8 or holds a
/// control character is an error, never an empty or partial snapshot. A metadata problem with one
/// entry (it vanished while the snapshot ran) is not: that entry is recorded without size or time.
/// The shared Git environment reads no user configuration, so files that only the user's global
/// excludes file ignores would be listed; pass `excludes` (see [`global_excludes_file`]) to hide
/// them. Repository-configured clean filters still run, as for [`collisions`]: point this only at
/// repositories you trust.
pub fn worktree_state(
    git_path: &Path,
    repository: &Path,
    deadline: Instant,
    excludes: Option<&Path>,
) -> Result<WorktreeState> {
    let git = worktree_git(git_path, repository, deadline);
    // Exit 1 is an unborn branch (`--quiet` makes it silent); anything else is a real failure.
    let (code, out) = git.run_code(
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        None,
        WORKTREE_BYTES,
        true,
    )?;
    let head = if code == 0 {
        let oid = lossy(&out).trim().to_owned();
        if !is_oid(&oid) {
            return Err(Error::Invalid("git returned an invalid HEAD".into()));
        }
        Some(oid)
    } else {
        None
    };
    // Status paths are relative to the top level, which `repository` may be inside.
    let top = git.run(&["rev-parse", "--show-toplevel"], None, WORKTREE_BYTES)?;
    let top = top.strip_suffix(b"\n").unwrap_or(&top);
    let top = PathBuf::from(std::ffi::OsStr::from_bytes(top));
    // A path that cannot be handed to Git is an error, not a reason to list what it would hide.
    let excludes = excludes
        .map(|path| match path.to_str() {
            Some(path) if Path::new(path).is_absolute() => Ok(format!("core.excludesFile={path}")),
            _ => Err(Error::Invalid(
                "the excludes file is not an absolute UTF-8 path".into(),
            )),
        })
        .transpose()?;
    let mut args = Vec::new();
    if let Some(setting) = &excludes {
        args.extend(["-c", setting]);
    }
    args.extend([
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--no-renames",
    ]);
    let status = git.run(&args, None, WORKTREE_BYTES)?;
    let mut entries = BTreeMap::new();
    for record in status.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        // "XY path"
        if record.len() < 4 || record[2] != b' ' {
            return Err(Error::Invalid("unrecognized git status record".into()));
        }
        let path = status_path(&record[3..])?;
        if in_git_dir(path.strip_suffix('/').unwrap_or(&path)) {
            continue;
        }
        if entries.len() >= WORKTREE_ENTRIES {
            return Err(Error::Invalid(format!(
                "more than {WORKTREE_ENTRIES} changed paths"
            )));
        }
        let (size, mtime_ns) = entry_metadata(&top.join(path.trim_end_matches('/')));
        entries.insert(
            path,
            WorktreeEntry {
                status: lossy(&record[..2]),
                size,
                mtime_ns,
            },
        );
    }
    let state = WorktreeState { head, entries };
    debug_assert!(state.valid());
    Ok(state)
}

/// Paths touched by the non-merge commits that `after` has and `before` lacks, and that were
/// committed at or after `since` (unix seconds). A checkout, pull or merge brings in commits made
/// earlier or by others, and a merge commit only combines them; neither is this call's write.
fn commit_paths(
    git: &Git,
    before: Option<&str>,
    after: Option<&str>,
    since: u64,
    out: &mut BTreeSet<String>,
) -> Result<()> {
    let Some(after) = after else {
        return Ok(());
    };
    // Git reads `u64::MAX` as "no limit".
    let max_age = format!("--max-age={}", since.min(i64::MAX as u64));
    let excluded = before.map(|before| format!("^{before}"));
    let mut args = vec![
        "log",
        "--no-merges",
        "--name-only",
        "--format=",
        "-z",
        "--no-renames",
        // Repo-local config must not change what `log` prints or which paths it names.
        "--no-show-signature",
        "--no-notes",
        "--no-relative",
        "--root",
        &max_age,
        "--end-of-options",
        after,
    ];
    args.extend(excluded.as_deref());
    args.push("--");
    let listed = git.run(&args, None, WORKTREE_BYTES)?;
    for field in listed.split(|b| *b == 0).filter(|f| !f.is_empty()) {
        out.insert(utf8_path(field)?);
    }
    Ok(())
}

/// The paths whose state differed between `before` and `after`: in one but not the other, or with
/// a different status, size or modification time, plus, when `HEAD` moved, the paths of the
/// non-merge commits committed at or after `since` (unix seconds; the time of the earlier
/// snapshot). A branch switch, pull or merge therefore reports only what it left uncommitted,
/// not the commits it brought in. `.git/` is never reported.
///
/// This observes changes during the interval; it does not attribute them to one caller, since
/// anything else writing the checkout then is included. Size and modification time can miss a
/// rewrite of an already-dirty file that keeps its size within the filesystem's timestamp
/// resolution. Any Git failure, a passed `deadline` or output over the budget is an error, never
/// an empty result.
pub fn changed_during(
    git_path: &Path,
    repository: &Path,
    before: &WorktreeState,
    after: &WorktreeState,
    since: u64,
    deadline: Instant,
) -> Result<Observed> {
    if !before.valid() || !after.valid() {
        return Err(Error::Invalid("invalid working-tree snapshot".into()));
    }
    let mut changed: BTreeSet<String> = before
        .entries
        .keys()
        .chain(after.entries.keys())
        .filter(|path| before.entries.get(*path) != after.entries.get(*path))
        .cloned()
        .collect();
    if Instant::now() >= deadline {
        return Err(Error::Invalid("deadline passed".into()));
    }
    if before.head != after.head {
        let git = worktree_git(git_path, repository, deadline);
        commit_paths(
            &git,
            before.head.as_deref(),
            after.head.as_deref(),
            since,
            &mut changed,
        )?;
    }
    // A directory entry is reported by its plain path.
    let changed: BTreeSet<String> = changed
        .into_iter()
        .map(|path| path.strip_suffix('/').map_or(path.clone(), str::to_owned))
        .filter(|path| !in_git_dir(path))
        .collect();
    let truncated = changed.len() > OBSERVED_PATHS;
    Ok(Observed {
        paths: changed.into_iter().take(OBSERVED_PATHS).collect(),
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landing_lines_order_alike_from_both_checkouts_and_never_guess() {
        let peer = |name: &str, started: Option<i64>| AdvisoryPeer {
            fork: Some("a".repeat(40)),
            name: name.into(),
            commit: "c".repeat(40),
            kind: "ref".into(),
            paths: BTreeSet::new(),
            conflict: true,
            started,
            branch: Some(name.trim_start_matches("origin/").into()),
        };
        let snapshot = |head: Option<&str>, started: Option<i64>, peers| AdvisorySnapshot {
            base_name: "main".into(),
            base_commit: "a".repeat(40),
            head: "b".repeat(40),
            observed_at: 1,
            peers,
            incomplete: false,
            head_started: started,
            head_branch: head.map(Into::into),
            head_conflicts_with_base: false,
        };
        // A tie goes to the lower branch name, whichever checkout looks.
        let from_a = snapshot(Some("alpha"), Some(5), vec![peer("origin/beta", Some(5))]);
        let from_b = snapshot(Some("beta"), Some(5), vec![peer("origin/alpha", Some(5))]);
        assert!(from_a.landing_lines()[0].contains("This branch should land first"));
        assert!(
            from_b.landing_lines()[0]
                .contains("origin/alpha should land first (no known fact sets them apart")
        );
        // An unknown start, or a tie with a detached HEAD, gives no order.
        let unknown = snapshot(Some("alpha"), Some(5), vec![peer("beta", None)]);
        assert!(unknown.landing_lines()[0].contains("No landing order: a start time is unknown"));
        let detached = snapshot(None, Some(5), vec![peer("beta", Some(5))]);
        assert!(detached.landing_lines()[0].contains("HEAD is detached"));
        // Past three conflicts, the rest are counted.
        let many = snapshot(
            Some("alpha"),
            Some(5),
            ["b", "c", "d", "e"].map(|n| peer(n, Some(9))).to_vec(),
        );
        let lines = many.landing_lines();
        assert_eq!(lines.len(), 4);
        assert!(lines[3].contains("1 more branches conflict with HEAD"));
    }

    #[test]
    fn landing_order_prefers_open_pull_request_then_finished_then_earliest_start() {
        let work = |id: &str, pr: bool, finished: bool, started: Option<i64>| LandingFacts {
            open_pull_request: pr,
            finished,
            started,
            id: id.into(),
        };
        let lands = |a: &LandingFacts, b: &LandingFacts| {
            let (first, _, why) = a.first(b);
            (first.id.clone(), why)
        };
        // An open pull request wins over an earlier, finished start.
        let pr = work("b", true, false, Some(200));
        let done = work("a", false, true, Some(100));
        assert_eq!(
            lands(&pr, &done),
            ("b".into(), "it has an open pull request")
        );
        assert_eq!(
            lands(&done, &pr),
            ("b".into(), "it has an open pull request")
        );
        // Finished or handed over wins over an earlier start.
        let early = work("a", false, false, Some(100));
        let finished = work("b", false, true, Some(200));
        assert_eq!(lands(&early, &finished).1, "it is finished or handed over");
        assert_eq!(lands(&early, &finished).0, "b");
        // Then the earlier start; an unknown start counts as latest.
        let late = work("c", false, false, Some(300));
        assert_eq!(lands(&late, &early), ("a".into(), "it started first"));
        assert_eq!(
            lands(&late, &work("0", false, false, None)),
            ("c".into(), "it started first")
        );
        assert_eq!(lands(&early, &work("z", false, false, Some(200))).0, "a");
        // Equal facts: the lower id, whichever side asks.
        let (x, y) = (
            work("x", true, false, Some(5)),
            work("y", true, false, Some(5)),
        );
        assert_eq!(lands(&y, &x).0, "x");
        assert_eq!(lands(&x, &y).0, "x");
        assert!(lands(&x, &y).1.contains("lower name"));
    }

    #[test]
    fn parses_git_versions() {
        assert_eq!(
            parse_version("git version 2.50.1 (Apple Git-155)"),
            Some((2, 50))
        );
        assert_eq!(parse_version("git version 2.43.0"), Some((2, 43)));
        assert_eq!(parse_version("nonsense"), None);
    }

    #[test]
    fn parses_history_log_records_and_rejects_malformed_ones() {
        // Two paths, then a commit with no paths and no email, then one path with a newline.
        let log = b"\0A@x.invalid\0Ann\x00100\0Revert \"x\"\0\nsrc/a\0b\0\0\0\x00200\0s\0\0c@x.invalid\0C\x00300\0s\0\n\nodd\0";
        let commits = parse_history(log).unwrap();
        type Seen<'a> = (&'a str, &'a str, i64, &'a str, Vec<&'a str>);
        let seen: Vec<Seen> = commits
            .iter()
            .map(|c| {
                let paths = c.paths.iter().map(String::as_str).collect();
                (
                    c.author.as_str(),
                    c.name.as_str(),
                    c.at,
                    c.subject.as_str(),
                    paths,
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                (
                    "a@x.invalid",
                    "ann",
                    100,
                    "Revert \"x\"",
                    vec!["src/a", "b"]
                ),
                ("", "", 200, "s", vec![]),
                ("c@x.invalid", "c", 300, "s", vec!["\nodd"]),
            ]
        );
        assert!(parse_history(b"").unwrap().is_empty());
        assert!(parse_history(b"\0a@x.invalid\0a\0soon\0s\0").is_err());
        assert!(parse_history(b"\0a@x.invalid\0a\0").is_err());
        assert!(parse_history(b"path\0").is_err());
    }

    #[test]
    fn bots_lockfiles_and_changelogs_are_left_out() {
        assert!(is_bot(
            "dependabot[bot]",
            "49699333+dependabot[bot]@users.noreply.github.com"
        ));
        assert!(is_bot("release-bot", "x@example.invalid"));
        assert!(is_bot("ci", "deploy_bot@example.invalid"));
        assert!(!is_bot("abbott", "robot.builder@example.invalid"));
        assert!(is_noise_path("engine/Cargo.lock"));
        assert!(is_noise_path("CHANGELOG.md"));
        assert!(is_noise_path("docs/changelog"));
        assert!(!is_noise_path("src/lock.rs"));
        assert!(!is_noise_path("yarn.lock.md"));
    }

    #[test]
    fn the_default_global_excludes_file_is_used_only_when_it_exists() {
        use std::ffi::OsStr;
        let dir = tempfile::tempdir().unwrap();
        let (xdg, home) = (dir.path().join("xdg"), dir.path().join("home"));
        let (xdg, home) = (xdg.as_os_str(), home.as_os_str());
        assert_eq!(default_excludes(Some(xdg), Some(home)), None);
        let in_home = Path::new(home).join(".config/git");
        std::fs::create_dir_all(&in_home).unwrap();
        std::fs::write(in_home.join("ignore"), "x\n").unwrap();
        assert_eq!(
            default_excludes(None, Some(home)),
            Some(in_home.join("ignore"))
        );
        // An empty variable counts as unset; a set XDG_CONFIG_HOME wins.
        assert_eq!(
            default_excludes(Some(OsStr::new("")), Some(home)),
            Some(in_home.join("ignore"))
        );
        assert_eq!(default_excludes(Some(xdg), Some(home)), None);
        assert_eq!(default_excludes(None, None), None);
    }

    #[test]
    fn the_excludes_setting_is_classified_not_guessed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ignore");
        std::fs::write(&file, "x\n").unwrap();
        let text = format!("{}\n", file.display());
        // Not set: the default applies.
        assert_eq!(classify_excludes(Some(1), b"").unwrap(), None);
        // Set to an existing file, a missing one, or nothing.
        assert_eq!(
            classify_excludes(Some(0), text.as_bytes()).unwrap(),
            Some(Some(file))
        );
        let missing = dir.path().join("missing");
        let missing = format!("{}\n", missing.display());
        assert_eq!(
            classify_excludes(Some(0), missing.as_bytes()).unwrap(),
            Some(None)
        );
        assert_eq!(classify_excludes(Some(0), b"\n").unwrap(), Some(None));
        // Unknown: other statuses, a signal, unreadable or unusable values.
        assert!(classify_excludes(Some(2), b"").is_err());
        assert!(classify_excludes(Some(128), b"/x\n").is_err());
        assert!(classify_excludes(None, b"").is_err());
        assert!(classify_excludes(Some(0), b"relative/path\n").is_err());
        assert!(classify_excludes(Some(0), b"/bad\xff\n").is_err());
        assert!(classify_excludes(Some(0), &vec![b'a'; 4097]).is_err());
    }

    #[test]
    fn an_unusable_excludes_path_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let soon = Instant::now() + std::time::Duration::from_secs(5);
        let odd = Path::new(std::ffi::OsStr::from_bytes(b"/odd\xff"));
        for path in [odd, Path::new("relative")] {
            assert!(worktree_state(Path::new("git"), dir.path(), soon, Some(path)).is_err());
        }
    }

    /// A stand-in `git` that runs `body`, to exercise how the excludes lookup reads its result.
    fn fake_git(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("git");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn the_excludes_lookup_fails_closed_when_git_cannot_answer() {
        let dir = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let file = dir.path().join("ignore");
        std::fs::write(&file, "x\n").unwrap();
        let ask = |body: &str, wait: u64| {
            let git = fake_git(dir.path(), body);
            global_excludes_file(
                &git,
                repo.path(),
                Instant::now() + std::time::Duration::from_millis(wait),
            )
        };
        assert_eq!(
            ask(&format!("echo '{}'", file.display()), 5000).unwrap(),
            Some(file.clone())
        );
        assert!(ask("exit 2", 5000).is_err());
        assert!(ask("exec sleep 5", 300).is_err());
        let missing = global_excludes_file(
            &dir.path().join("no-such-git"),
            repo.path(),
            Instant::now() + std::time::Duration::from_secs(5),
        );
        assert!(missing.is_err());
        // Exit status 1 is Git saying nothing is set: not an error.
        assert!(ask("exit 1", 5000).is_ok());
    }

    #[test]
    fn shortens_ref_names() {
        assert_eq!(short("refs/heads/a/b"), "a/b");
        assert_eq!(short("refs/remotes/origin/a"), "origin/a");
        assert_eq!(short("HEAD"), "HEAD");
    }
}

/// Maximum number of stale-base Stop refusals allowed for the exact same `HEAD` commit (#883).
pub const MAX_STALE_BASE_REFUSALS: u32 = 2;

/// Default bounded timeout for `git fetch` during stale-base Stop checks.
pub const DEFAULT_STALE_BASE_FETCH_TIMEOUT_MS: u64 = 3_000;

/// Inputs for the stale-base `Stop` hook gate (#883 Slice 1).
#[derive(Clone, Debug)]
pub struct StaleBaseCheckRequest {
    /// Absolute path to the `git` executable.
    pub git: PathBuf,
    /// Working tree root of the repository.
    pub repository: PathBuf,
    /// Remote name to fetch (default `"origin"`).
    pub remote: String,
    /// Default base branch name (default `"main"`).
    pub default_branch: String,
    /// Target branch of the current work (must match `default_branch` to enforce).
    pub target_branch: String,
    /// Whether the stale-base gate is enabled (on by default unless `.agentscm/no-stale-base-gate` opts out).
    pub enabled: bool,
    /// Whether this session is driven interactively by a person (never refuse).
    pub human_driven: bool,
    /// Whether the host supports a `Stop` hook (if false, returns advisory `Unknown`).
    pub host_has_stop_hook: bool,
    /// Whether the only detected conflict is with an unmerged peer branch (never refuse).
    pub peer_only_conflict: bool,
    /// Number of times this exact `HEAD` commit has already been refused.
    pub prior_refusals_for_head: u32,
    /// Bounded time budget for the `git fetch` + `git merge-tree` check.
    pub timeout: std::time::Duration,
}

/// Outcome of the stale-base `Stop` hook check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum StaleBaseVerdict {
    /// Branch cleanly merges with the fetched base or already contains it.
    Clean,
    /// Commutative AST auto-merge resolved the stale-base conflict at 0 LLM tokens.
    AstAutoMerged,
    /// Non-refusal guard fired (disabled, human session, cap reached, peer-only, resolving).
    Allow { reason: &'static str },
    /// Check could not complete (fetch failed/timed out, host lacks Stop hook); never refuse.
    Unknown { reason: String },
    /// Branch conflicts with the fetched base; refuse with one imperative line.
    Refuse {
        head_sha: String,
        base_sha: String,
        conflicted_paths: Vec<String>,
        imperative_line: String,
    },
}

/// Tracks per-`HEAD` refusal counts so the same commit is never refused more than twice (#883).
#[derive(Clone, Debug, Default)]
pub struct StaleBaseRefusalTracker {
    counts: HashMap<String, u32>,
}

impl StaleBaseRefusalTracker {
    pub fn count(&self, head_sha: &str) -> u32 {
        self.counts.get(head_sha).copied().unwrap_or(0)
    }

    pub fn record_refusal(&mut self, head_sha: &str) -> u32 {
        let entry = self.counts.entry(head_sha.to_owned()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }
}

/// Returns true unless the repository explicitly opted out of the stale-base Stop gate
/// via `.agentscm/no-stale-base-gate` (enabled by default).
pub fn stale_base_gate_enabled(repo_root: &Path) -> bool {
    !repo_root.join(".agentscm/no-stale-base-gate").is_file()
}

fn is_default_target(target: &str, default_branch: &str) -> bool {
    let t = target.trim().trim_start_matches("refs/heads/");
    let d = default_branch.trim().trim_start_matches("refs/heads/");
    !d.is_empty() && t == d
}

fn format_stale_base_imperative(remote: &str, default_branch: &str, paths: &[String]) -> String {
    let shown: Vec<&str> = paths.iter().take(5).map(String::as_str).collect();
    let suffix = if paths.len() > shown.len() {
        format!(" (+{} more)", paths.len() - shown.len())
    } else {
        String::new()
    };
    format!(
        "Branch conflicts with {remote}/{default_branch} in {}{suffix}; run `git fetch {remote} {default_branch} && git merge {remote}/{default_branch}` before finishing.",
        shown.join(", ")
    )
}

fn try_ast_auto_merge(
    git: &Git,
    req: &StaleBaseCheckRequest,
    head: &str,
    base: &str,
    paths: &[String],
) -> Option<()> {
    use crate::ast_merge::{AstMergeOutcome, MergeLang, commutative_ast_merge};
    let safe_lang = |p: &str| {
        crate::store::validate_path(p).ok()?;
        (!p.split('/').any(|s| s.eq_ignore_ascii_case(".git"))).then(|| MergeLang::from_path(p))?
    };
    if paths.is_empty() || paths.iter().any(|p| safe_lang(p).is_none()) {
        return None;
    }
    let run = |args: &[&str]| git.run(args, None, OUTPUT).ok();
    let mb_args = ["merge-base", "--all", "--end-of-options", base, head];
    let mb = git.text(&mb_args).ok()?;
    (!mb.is_empty() && !mb.contains('\n')).then_some(())?;
    let blob =
        |r: &str, p: &str| String::from_utf8(run(&["cat-file", "blob", &format!("{r}:{p}")])?).ok();
    let mut merged = Vec::with_capacity(paths.len());
    for p in paths {
        let (lang, ours, theirs) = (safe_lang(p)?, blob(head, p)?, blob(base, p)?);
        let out = commutative_ast_merge(lang, &blob(&mb, p)?, &ours, &theirs);
        let AstMergeOutcome::Merged { content, .. } = out else {
            return None;
        };
        merged.push((p.as_str(), content));
    }
    run(&["status", "--porcelain", "--untracked-files=no"]).filter(|o| o.is_empty())?;
    (git.text(&["rev-parse", "HEAD"]).ok().as_deref() == Some(head)).then_some(())?;
    let abort = || {
        let dl = Some(Instant::now() + std::time::Duration::from_secs(5));
        let c = Git {
            exe: git.exe,
            repository: git.repository,
            deadline: dl,
        };
        let _ = c.run(&["merge", "--abort"], None, OUTPUT);
    };
    let id = git
        .text(&["log", "-1", "--format=%an%n%ae", head])
        .unwrap_or_default();
    let (n, e) = id
        .split_once('\n')
        .map(|(n, e)| (n.trim(), e.trim()))
        .filter(|(n, e)| !n.is_empty() && !e.is_empty())
        .unwrap_or(("AgentSCM", "agentscm@localhost"));
    let (nc, ec) = (format!("user.name={n}"), format!("user.email={e}"));
    let merge = [
        "-c",
        &nc,
        "-c",
        &ec,
        "merge",
        "--no-commit",
        "--no-ff",
        "--end-of-options",
        base,
    ];
    if git.run_code(&merge, None, OUTPUT, true).is_err() {
        abort();
        return None;
    }
    let applied = (|| -> Option<()> {
        let unmerged: BTreeSet<String> = nul_fields(&run(&["ls-files", "--unmerged", "-z"])?)
            .map(|r| {
                let (m, p) = r.split_once('\t')?;
                matches!(m.split_whitespace().next(), Some("100644" | "100755"))
                    .then(|| p.to_owned())
            })
            .collect::<Option<_>>()?;
        if unmerged != paths.iter().cloned().collect::<BTreeSet<_>>() {
            return None;
        }
        let repo_canon = std::fs::canonicalize(&req.repository).ok()?;
        for (path, content) in &merged {
            let target = req.repository.join(path);
            let ok = std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_file())
                && std::fs::canonicalize(&target).ok() == Some(repo_canon.join(path));
            ok.then(|| std::fs::write(&target, content).ok())??;
        }
        let mut add = vec!["add", "--"];
        add.extend(paths.iter().map(String::as_str));
        run(&add)?;
        let (r, d) = (&req.remote, &req.default_branch);
        let msg = format!("Merge {r}/{d} via commutative AST union");
        let mut cmd = vec!["-c", &nc, "-c", &ec, "-c", "commit.gpgsign=false"];
        cmd.extend(["commit", "--no-edit", "-m", &msg]);
        run(&cmd)?;
        Some(())
    })();
    if applied.is_none() {
        abort();
    }
    applied
}

/// Evaluates whether the current `HEAD` conflicts with the fetched default base branch (#883).
///
/// Reuses `merge_tree()` and `unmerged_paths()` from this module. Honors every non-refusal guard:
/// opt-out disabled, human sessions, hosts without `Stop` hooks, non-default target branches,
/// active conflict resolution, peer-only conflicts, 2-refusal cap per `HEAD`, and fetch timeouts.
pub fn stale_base_stop_check(req: &StaleBaseCheckRequest) -> StaleBaseVerdict {
    if !req.enabled {
        return StaleBaseVerdict::Allow { reason: "disabled" };
    }
    if req.human_driven {
        return StaleBaseVerdict::Allow {
            reason: "human_driven",
        };
    }
    if !req.host_has_stop_hook {
        return StaleBaseVerdict::Unknown {
            reason: "host_without_stop_hook".into(),
        };
    }
    if !is_default_target(&req.target_branch, &req.default_branch) {
        return StaleBaseVerdict::Allow {
            reason: "non_default_target",
        };
    }
    if req.peer_only_conflict {
        return StaleBaseVerdict::Allow {
            reason: "peer_only_conflict",
        };
    }
    if req.prior_refusals_for_head >= MAX_STALE_BASE_REFUSALS {
        return StaleBaseVerdict::Allow {
            reason: "refusal_cap_reached",
        };
    }

    let deadline = Instant::now() + req.timeout;
    let git = Git {
        exe: &req.git,
        repository: &req.repository,
        deadline: Some(deadline),
    };
    // Never refuse while the agent is actively resolving merge conflicts (unmerged index paths).
    match git.run(
        &["ls-files", "--unmerged", "-z"],
        None,
        ADVISORY_BYTES as u64,
    ) {
        Ok(listed) if !listed.is_empty() => {
            return StaleBaseVerdict::Allow {
                reason: "resolving_conflict",
            };
        }
        Ok(_) => {}
        Err(err) => {
            return StaleBaseVerdict::Unknown {
                reason: format!("unmerged_paths_check_failed: {err}"),
            };
        }
    }
    let Ok(head_sha) = resolve(&git, "HEAD") else {
        return StaleBaseVerdict::Unknown {
            reason: "head_unresolvable".into(),
        };
    };

    let base_ref = format!("{}/{}", req.remote, req.default_branch);
    if resolve(&git, &base_ref).is_err() {
        return StaleBaseVerdict::Unknown {
            reason: format!("base_ref_unresolvable: {base_ref}"),
        };
    }

    // Fetch the remote default branch with a bounded deadline; any failure or timeout fails open.
    let fetch_args = [
        "fetch",
        "--no-tags",
        "--quiet",
        "--end-of-options",
        &req.remote,
        &req.default_branch,
    ];
    if let Err(err) = git.run(&fetch_args, None, OUTPUT) {
        return StaleBaseVerdict::Unknown {
            reason: format!("fetch_failed: {err}"),
        };
    }

    let Ok(base_sha) = resolve(&git, &base_ref) else {
        return StaleBaseVerdict::Unknown {
            reason: format!("base_ref_unresolvable: {base_ref}"),
        };
    };

    // If HEAD already contains the fetched base commit, no stale-base conflict is possible.
    if let Ok((0, _)) = git.run_code(
        &[
            "merge-base",
            "--is-ancestor",
            "--end-of-options",
            &base_sha,
            &head_sha,
        ],
        None,
        OUTPUT,
        true,
    ) {
        return StaleBaseVerdict::Clean;
    }

    let verdict = merge_tree(&git, &base_sha, &head_sha);
    match verdict["result"].as_str() {
        Some("clean") => StaleBaseVerdict::Clean,
        Some("conflict") => {
            let conflicted_paths: Vec<String> = verdict["conflicted_paths"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if verdict["conflicted_paths_total"].as_u64() == Some(conflicted_paths.len() as u64)
                && try_ast_auto_merge(&git, req, &head_sha, &base_sha, &conflicted_paths).is_some()
            {
                return StaleBaseVerdict::AstAutoMerged;
            }
            let imperative_line =
                format_stale_base_imperative(&req.remote, &req.default_branch, &conflicted_paths);
            StaleBaseVerdict::Refuse {
                head_sha,
                base_sha,
                conflicted_paths,
                imperative_line,
            }
        }
        _ => StaleBaseVerdict::Unknown {
            reason: verdict["reason"]
                .as_str()
                .unwrap_or("merge_tree_error")
                .to_owned(),
        },
    }
}

#[cfg(test)]
#[path = "stale_base_gate_test.rs"]
mod stale_base_gate_tests;
