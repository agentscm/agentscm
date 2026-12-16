#!/usr/bin/env bash
# Bound the main and current checkouts' Cargo targets and local-validation's
# managed shared caches. An explicit CARGO_TARGET_DIR is checked alone.
#
# A full clean forces a full rebuild on the next build. Cargo does
# not wait for a build already running in that checkout (checked: a clean
# started mid-build returned immediately), so avoid running it while another
# session builds in that checkout.
#
# Usage: .agents/bound-target.sh [-n|--dry-run] [--report] [--managed-only] [--limit-mb MiB]
set -euo pipefail

dry=0
report=0
managed_only=0
limit_mb=
while (( $# )); do
  case "$1" in
    -n | --dry-run) dry=1 ;;
    --report) report=1 ;;
    --managed-only) managed_only=1 ;;
    --limit-mb)
      if ! [[ "${2:-}" =~ ^[1-9][0-9]*$ ]]; then
        echo "--limit-mb must be a positive integer" >&2
        exit 2
      fi
      limit_mb=$2
      shift
      ;;
    *)
      echo "usage: $0 [-n|--dry-run] [--report] [--managed-only] [--limit-mb MiB]" >&2
      exit 2
      ;;
  esac
  shift
done

limit=${limit_mb:-${AGENTSCM_TARGET_LIMIT_GB:-15}}
if ! [[ "$limit" =~ ^[1-9][0-9]*$ ]]; then
  echo "AGENTSCM_TARGET_LIMIT_GB must be a positive integer" >&2
  exit 2
fi
kib_per_unit=1048576
[[ -z "$limit_mb" ]] || kib_per_unit=1024

main_wt=$(git worktree list --porcelain | awk '/^worktree / && !seen {print substr($0, 10); seen=1}')
here=$(git rev-parse --show-toplevel)
[[ "$main_wt" == "$here" ]] && checkouts=("$here") || checkouts=("$main_wt" "$here")

if (( ! managed_only )); then
  for co in "${checkouts[@]}"; do
    manifest="$co/engine/Cargo.toml"
    [[ -f "$manifest" ]] || manifest="$co/Cargo.toml"
    [[ -f "$manifest" ]] || continue
    dir=${CARGO_TARGET_DIR:-${manifest%/*}/target}
    if [[ -d "$dir" ]] && usage=$(du -sk -- "$dir" 2>/dev/null); then
      kib=${usage%%$'\t'*}
      gib=$(awk -v kib="$kib" 'BEGIN{printf "%.3f", kib / 1048576}')
      if awk -v kib="$kib" -v limit="$limit" -v units="$kib_per_unit" 'BEGIN{exit !(kib > limit * units)}'; then
        if (( dry )); then
          echo "would clean $dir ($gib GiB)"
        elif err=$(cargo clean --manifest-path "$manifest" 2>&1 </dev/null); then
          echo "cleaned $dir ($gib GiB)"
        else
          echo "kept $dir ($gib GiB): ${err%%$'\n'*}"
        fi
      elif (( report )); then
        echo "kept $dir ($gib GiB)"
      fi
    fi
    [[ -z "${CARGO_TARGET_DIR:-}" ]] || break
  done
fi

[[ -z "${CARGO_TARGET_DIR:-}" ]] || exit 0
cache_parent="${XDG_CACHE_HOME:-$HOME/.cache}/agentscm"
[[ "$cache_parent" != \~/* ]] || cache_parent="$HOME/${cache_parent:2}"
[[ -d "$cache_parent" ]] || exit 0

python3 -I - "$cache_parent" "$here/.github/local-validation/checks.json" \
  "$limit" "$kib_per_unit" "$dry" "$report" <<'PY'
from contextlib import ExitStack
import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys

parent = Path(sys.argv[1])
manifest = Path(sys.argv[2])
limit, kib_per_unit, dry, report = map(int, sys.argv[3:])
limit *= kib_per_unit
checks = {"static", "test", "hub-ui", "hub-saas", "control-plane"}
if manifest.is_file():
    checks = {entry["dir"] for entry in json.loads(manifest.read_bytes())["checks"]}


def sweep(locks):
    total = 0
    candidates = []
    for target in sorted(parent.glob("monorepo-*-target")):
        if target.is_symlink() or not target.is_dir():
            continue
        lock = locks.enter_context(target.with_name(f".{target.name}.lock").open("a"))
        active = False
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            active = True
        if target.is_symlink() or not target.is_dir():
            continue
        usage = subprocess.run(["du", "-sk", "--", target], stdout=subprocess.PIPE, text=True)
        if not usage.stdout:
            continue
        kib = int(usage.stdout.split(maxsplit=1)[0])
        if active:
            total += kib
            if report:
                print(f"kept {target} ({kib / 1048576:.3f} GiB) (active)")
        elif target.name.removeprefix("monorepo-").removesuffix("-target") not in checks or kib > limit:
            clean(target, kib)
        else:
            total += kib
            candidates.append((target.stat().st_mtime_ns, -kib, target))

    for _, neg_kib, target in sorted(candidates):
        kib = -neg_kib
        if total > 3 * limit:
            clean(target, kib)
            total -= kib
        elif report:
            print(f"kept {target} ({kib / 1048576:.3f} GiB)")


def clean(target, kib):
    if not dry:
        subprocess.run(["rm", "-rf", "--", target], check=True)
    action = "would clean" if dry else "cleaned"
    print(f"{action} {target} ({kib / 1048576:.3f} GiB)")


# Serialize sweeps so each uses one budget snapshot. Builders only take their
# own sibling lock, so a sweep never waits for an active build.
with ExitStack() as locks:
    sweep_lock = os.open(parent, os.O_RDONLY)
    locks.callback(os.close, sweep_lock)
    fcntl.flock(sweep_lock, fcntl.LOCK_EX)
    sweep(locks)
PY
