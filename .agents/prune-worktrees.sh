#!/usr/bin/env bash
# Remove worktrees whose work is finished: the branch's newest same-repo PR is
# merged or closed (none open), and the worktree's HEAD is that PR's head
# commit or behind it. That check uses `gh`. Also remove clean, unlocked
# detached worktrees in origin/main that have been idle for three days.
#
# Committed work is never lost — branches are kept — and `git worktree remove`
# without --force refuses dirty, untracked, locked, or submodule trees.
# Gitignored files (node_modules, .env, local settings) ARE deleted; that is
# the disk being reclaimed. Never touches the main checkout, the current one,
# or a branch with no PR (a fresh worktree hasn't opened one yet).
# To protect a worktree: `git worktree lock <path>`.
#
# Usage: .agents/prune-worktrees.sh [-n|--dry-run]
set -euo pipefail

dry=""
case "${1:-}" in
  "") ;;
  -n | --dry-run) dry=1 ;;
  *)
    echo "usage: $0 [-n|--dry-run]" >&2
    exit 2
    ;;
esac

git worktree prune ${dry:+-n}
main_wt=$(git worktree list --porcelain | awk '/^worktree / && !seen {print substr($0, 10); seen=1}')
here=$(git rev-parse --show-toplevel)

prune_branches() {
git worktree list --porcelain |
  awk '/^worktree /{p = substr($0, 10)} /^branch refs\/heads\//{print p "\t" substr($0, 19)}' |
  while IFS=$'\t' read -r path branch; do
    [[ "$path" == "$main_wt" || "$path" == "$here" ]] && continue
    # "STATE OID" of the newest same-repo PR, "OPEN" if any is open, "" if none.
    read -r state oid < <(gh pr list --head "$branch" --state all \
      --json state,headRefOid,isCrossRepository \
      --jq 'map(select(.isCrossRepository | not))
        | if any(.state == "OPEN") then "OPEN" else ((.[0] // {}) | "\(.state // "") \(.headRefOid // "")") end' \
      </dev/null 2>/dev/null || true) || true
    [[ "${state:-}" == MERGED || "${state:-}" == CLOSED ]] || continue
    # A reused branch name or commits after the merge mean this isn't the PR's work.
    git -C "$path" merge-base --is-ancestor HEAD "$oid" 2>/dev/null || continue
    if [[ -n "$dry" ]]; then
      if [[ -n "$(git -C "$path" status --porcelain 2>/dev/null)" ]]; then
        echo "would keep $path ($branch, PR $state): dirty"
      else
        echo "would remove $path ($branch, PR $state)"
      fi
    elif err=$(git worktree remove "$path" 2>&1 </dev/null); then
      echo "removed $path ($branch, PR $state)"
    else
      echo "kept $path ($branch, PR $state): ${err%%$'\n'*}"
    fi
  done
}

if gh repo view --json nameWithOwner >/dev/null 2>&1; then
  prune_branches
else
  echo "gh unavailable for this repo; skipping branch PR lookup" >&2
fi

git show-ref --verify --quiet refs/remotes/origin/main || exit 0
python3 -I - "$here" "$dry" <<'PY'
import os
from pathlib import Path
import subprocess
import sys
import time


def git(*args):
    return subprocess.run(["git", *args], capture_output=True)


def old_enough(path, gitdir, cutoff):
    paths = [path, gitdir, gitdir / "HEAD", gitdir / "index", gitdir / "logs/HEAD"]
    for child in path.iterdir():
        paths.append(child)
        if not child.is_symlink() and child.is_dir():
            paths.extend(child.iterdir())
    for entry in paths:
        try:
            if entry.lstat().st_mtime > cutoff:
                return False
        except FileNotFoundError:
            if entry.parent != gitdir and entry != gitdir / "logs/HEAD":
                return False
    return True


here, dry = sys.argv[1:]
validation_base = Path(os.environ.get("AGENTSCM_LV_DIR")
                       or Path.home() / ".config/agentscm/local-validation")
validation = (validation_base.expanduser() / "monorepo-attestations/wt").resolve()
inventory = git("worktree", "list", "--porcelain", "-z")
inventory.check_returncode()
cutoff = time.time() - 3 * 86400
for record in os.fsdecode(inventory.stdout).split("\0\0")[1:]:
    if not record:
        continue
    fields = dict(field.partition(" ")[::2] for field in record.rstrip("\0").split("\0"))
    if "detached" not in fields or "locked" in fields:
        continue
    path = Path(fields["worktree"])
    physical = path.resolve()
    suffix = ("monorepo-attestations", "wt")
    if (physical in (Path(here).resolve(), validation) or path.parts[-2:] == suffix
            or physical.parts[-2:] == suffix):
        continue
    if git("-C", path, "merge-base", "--is-ancestor", "HEAD", "refs/remotes/origin/main").returncode:
        continue
    gitdir = git("-C", path, "rev-parse", "--git-dir")
    if gitdir.returncode:
        continue
    try:
        if not old_enough(path, path / os.fsdecode(gitdir.stdout.rstrip(b"\n")), cutoff):
            continue
    except OSError:
        continue
    # Reconfirm the checkout still has the detached HEAD from the inventory.
    if (git("-C", path, "symbolic-ref", "-q", "HEAD").returncode != 1
            or git("-C", path, "rev-parse", "HEAD").stdout.strip() != fields["HEAD"].encode()):
        continue
    status = git("-C", path, "--no-optional-locks", "status", "--porcelain")
    label = f"{path} (detached, in origin/main)"
    keep = "would keep" if dry else "kept"
    if status.returncode:
        print(f"{keep} {label}: git status failed")
    elif status.stdout:
        print(f"{keep} {label}: dirty")
    elif dry:
        print(f"would remove {label}")
    else:
        result = git("worktree", "remove", path)
        if result.returncode:
            reason = os.fsdecode(result.stderr).splitlines() or ["git worktree remove failed"]
            print(f"kept {label}: {reason[0]}")
        else:
            print(f"removed {label}")
PY
