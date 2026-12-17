---
title: "Early collision warnings (Git only)"
---

# Early collision warnings (Git only)

> APIs, CLI, storage and schemas may change between releases. See the [README](../README.md) for status and the [changelog](../CHANGELOG.md) for known limits.

`agentscm collisions` tells you, before a merge, which in-flight pieces of work in an existing Git repository change the same files. It is read-only, needs no migration and does not use the AgentSCM data directory. Status: implemented for local Git repositories; not a lock, not a prevention guarantee and not part of the native store.

**Run it only on repositories you trust.** It runs `git status` and `git merge-tree`, which execute any clean filters and custom merge drivers configured in the repository (the same as `git status` or `git merge` in your shell). Hooks and fsmonitor are turned off, but filters and merge drivers are not.

```bash
agentscm collisions                                # the repository in the current directory
agentscm collisions --git-dir ~/dev/app --worktrees
```

Options:

- `--git-dir <dir>`: a working directory of the repository. Default: the current directory.
- `--base <ref>`: what "in flight" is measured against. Default `origin/HEAD`, then `main`.
- `--refs <ref>...`: check only these refs (anything that resolves to a commit). Default: every local and remote branch with commits not in the base.
- `--active-days <n>`: without `--refs`, skip branches whose tip was committed more than `n` days ago. Default 14; `0` checks every branch. The report counts them in `inactive_refs_excluded`.
- `--include-merged`: also scan branches whose changes the base already has through a squash or rebase merge. By default they are skipped, because a branch that has already landed cannot collide with new work; the report counts them in `merged_refs_excluded`, and the text report says "N branches skipped: already merged". Branches merged by ancestry (plain merge or fast-forward) never appear, with or without this flag.
- `--worktrees`: also check each worktree's uncommitted changes (staged, unstaged and untracked), found with `git worktree list`. This is the many-agents-on-one-machine case.
- `--merge-order`: also check each branch tip against the base and suggest the merge order that needs the fewest new heads. See [merge order](#merge-order).
- `--history <days>`: instead of checking open branches, count past overlaps in history that already landed. See [past overlaps from history](#past-overlaps-from-history).
- `--estimate` (with `--history`): also repeat the period's merge commits with Git and estimate what coordination could have saved. See [estimate what AgentSCM would save](#estimate-what-agentscm-would-save).
- `--git <path>`: absolute Git executable. Default: the first `git` on `PATH`, then `/usr/bin/git`. Git 2.43 or newer is required; older Git is reported as an error, not guessed around.

- `--json` / `--text`: choose the output. On a terminal the default is a short text report; when stdout is not a terminal (a pipe, a script, the container) the default is JSON, as before. `--json` always prints the JSON below; `--text` forces the text report.

## The text report

```text
Checked 2 branches/worktrees against main · 1 pair touches the same files · 1 would conflict in git

Would conflict (git merge-tree):
  feat-invoices  ↔  feat-rounding   billing.rs

Same file is a warning, not proof of conflict. Uncommitted changes are never checked for conflicts. Add --worktrees to include uncommitted work, --json for the full report.
```

It lists conflicting pairs first (with the files that conflict), then pairs that only touch the same files (with the files both changed), up to 10 of each and 3 paths per pair, then the files that appear in the most pairs. It says when the scan was cut short or refs were skipped. Names are shown without control, invisible or bidirectional characters, with `"` shown as `'`, and cut at 300 characters. The numbers are the same as in the JSON report.

## What it reports (JSON)

One JSON value on stdout, `{"ok": true, "collisions": {...}}`. The exit status is nonzero only on errors, never because collisions were found.

```json
{
  "ok": true,
  "collisions": {
    "profile": "agentscm-git-collisions/v1",
    "git_version": "git version 2.50.1 (Apple Git-155)",
    "base": {"name": "main", "commit": "<oid>"},
    "active_days": 14,
    "inactive_refs_excluded": 0,
    "merged_refs_excluded": 0,
    "items": [
      {"id": "feat-a", "kind": "ref", "commit": "<oid>", "refs": ["refs/heads/feat-a"], "worktree": null, "paths_total": 3},
      {"id": "worktree:/work/app-2", "kind": "worktree", "commit": "<HEAD oid>", "refs": [], "worktree": "/work/app-2", "paths_total": 2}
    ],
    "collisions": [
      {
        "level": "conflict",
        "items": ["feat-c", "feat-d"],
        "shared_paths_total": 1,
        "shared_paths": ["h"],
        "git_merge": {"result": "conflict", "conflicted_paths_total": 1, "conflicted_paths": ["h"]}
      },
      {
        "level": "same-file",
        "items": ["feat-a", "worktree:/work/app-2"],
        "shared_paths_total": 1,
        "shared_paths": ["f"],
        "git_merge": {"result": "not-evaluated", "reason": "uncommitted changes have no commit to merge"}
      }
    ],
    "truncated": null,
    "skipped": [{"name": "feat-x", "reason": "..."}],
    "notes": ["..."]
  }
}
```

- An item is a branch tip (several refs at the same commit are one item) or a worktree with uncommitted changes. Branch paths are `git diff base...tip`; worktree paths come from `git status`. Renames count as both paths. Lists are capped at 50 paths, with the full count in `*_total`.
- `same-file` (warning): two items changed the same path (or one adds a file where the other has a directory of that name). **This is not proof that Git would conflict**; edits to different parts of a file usually merge cleanly.
- `conflict`: `git merge-tree --write-tree` between the two branch tips reported a conflict. `git_merge.result` is `clean`, `conflict`, `not-evaluated` (a side is uncommitted) or `error` (with a reason).
- Items on one line of history (one branch contains the other) and a worktree on or above a branch's tip (that branch's own author) are not reported against each other.
- Items that could not be analysed (for example no merge base with `--base`) are listed in `skipped`, not dropped silently.
- Items and collisions are sorted deterministically; `conflict` entries come first.
- `truncated` is `null` when the scan finished. The CLI never truncates. The service's `GET /v1/collisions` stops after 60 seconds (`"deadline"`; items it had no time to list are in `skipped`) or before its JSON would exceed 4 MiB (`"output"`), and returns the collisions found so far, in scan order, so a cut can drop a `conflict` while keeping an earlier `same-file`. A truncated report is not "nothing more found"; run the CLI for the full one. If the deadline passes before the branch or worktree list is read, the request fails instead.

## Merge order

When every pull request must be validated at its exact head, a merge that makes another
pull request conflict costs that one a new head and a new validation. `--merge-order`
predicts which branches can merge first and which should wait:

```text
Merge order (1 branch needs a new head):
  First, in any order: origin/feat-export, origin/feat-invoices, origin/fix-login
  Then, one at a time, update from the base and merge:
    origin/feat-rounding   conflicts with origin/feat-invoices, origin/fix-login
```

- A branch whose tip already conflicts with the base needs a new head whatever the order.
- Among the other branches, it finds the fewest that must get a new head so that every
  conflicting pair has one. If everything else merges first, each of them needs one new
  head, made just before its own merge. Ties follow the [landing order](#landing-order):
  locally that is the branch whose oldest commit is older (author date, which a rebase keeps),
  then the name that sorts first, keeps its head.
- JSON adds `merge_order`: `complete`, `merge_first` (branch ids), and `new_head_first`
  (each with `conflicts_with` and `base_conflicted_paths`). Without `--merge-order` there is
  no `merge_order` key.
- When the scan was cut short, a ref could not be checked, a merge check failed, or more
  than 16 branches conflict with each other, `merge_order` is
  `{"complete": false, "reason": "..."}` and no order is suggested.
- It is a prediction from pairwise `git merge-tree` results. Three branches can conflict
  together even when no two of them do, and a later push changes the answer. It sees only
  textual conflicts: two branches that merge cleanly can still break each other's tests. Uncommitted
  worktrees are not ordered. It costs one more `merge-tree` per branch.

To check a repository's open pull requests, fetch first, then pass their branches. The
recipe below selects pull requests from the same repository. A fork's head needs fetching
first, for example `git fetch origin pull/42/head:refs/pr/42`, then add `refs/pr/42`.

```bash
git fetch origin
gh pr list --json headRefName,isCrossRepository \
  --jq '.[] | select(.isCrossRepository | not) | "origin/" + .headRefName' |
  xargs agentscm collisions --merge-order --refs
```

## Landing order

When two pieces of in-flight work really conflict, one should land first and the other should
rebase or merge the base after it lands, rather than both repairing the same conflict. One rule
decides which, everywhere AgentSCM gives an order:

1. the work whose branch already has an open pull request (drafts count);
2. otherwise, Work that is finished or handed over;
3. otherwise, the work that started first;
4. otherwise, the lower Work id or branch name.

The local checks see only start times, and the line says so. In the edit hook's line and the Hub's
reply, a fact the rule needs that is unknown (a start time Git could not read, a pull request
stage the Hub could not settle) gives no order rather than a guess. `--merge-order`, which must
pick a set, ranks an unknown start last. The order is advisory and never refuses an edit, a start or a stop.
Locally it is given only for a proven conflict (Git's `merge-tree`); the edit hook's same-file
advice says same file is not proof of conflict. The Hub has no Git objects and cannot check for a
conflict, so it orders every overlap between live Works it can read, whoever started them: the
`agentscm_start` reply tells the Work that lands later to do other work, or end its turn and wait,
until the earlier one pushes its branch, then merge that branch before editing the shared lines.
A Hub with no forge connection for the repository sees no pull requests, so it skips the first
step and says so in the line. Only active Work whose lead is there (a recent report, or a session
still calling the Hub) is waited on: paused, blocked, handed-over or quiet Work gets no order, so
nobody waits on a session that may not come back. The Work that started first is not told; the
line goes only to the later start. Without the order, both agents in the
`evals/coordination-scenarios` `same_function` cases edited at once and needed a repair in 12 to
14 of 15 pairs; with it, 4 of 15.

The edit hook's session-start branch advisory checks this checkout's `HEAD` against each peer
branch that changes the same paths with `merge-tree`, when `HEAD` has commits beyond the base. It
skips `HEAD`'s own branch on a remote, peers whose changes the base already has (squash merges)
and peers that conflict with the base themselves, and gives no order at all while `HEAD`
conflicts with the base: such a conflict says nothing about the pair. Branches are then scanned
before dirty worktrees, with half the hook's time, so the check is not starved in a large
repository. A conflict gets one line naming the other branch, which lands first and why, and the
observation time, at most three lines and then a count; later pushes and other clones are
unknown. As with the CLI, `merge-tree` runs the repository's configured merge drivers and adds
unreferenced objects to it.

## Past overlaps from history

`agentscm collisions --history <days>` answers a different question: how often did people or
agents change the same file at about the same time in work that already landed? It needs no Hub,
no forge and no network. It runs only `git log` and `git rev-parse` on the repository's own
history and writes nothing, so it does not run clean filters or merge drivers. Bot accounts
(`[bot]`, or a name or email ending in `-bot` or `_bot`), lockfiles (`Cargo.lock`,
`package-lock.json`, `pnpm-lock.yaml`, `yarn.lock`) and changelogs are left out, and the notes say
how many.

```bash
agentscm collisions --history 30
```

```text
Read 212 commits by 6 authors on origin/main from the last 30 days · at least 9 overlaps in 7 files

By top directory:
  src   6 overlaps in 4 files
  docs   3 overlaps in 3 files

An overlap is a change to a file that a different author also changed in the 72 hours before it, by author date. Lower bound: a squash or rebase merge records when a change landed, not how long it was in flight, so work that overlapped before it landed is not counted. Authors are told apart by email, so several agents that commit as one person count as one author. Merge commits and work that never reached the base are not read.
```

- It reads the non-merge commits reachable from the base (`--base`, default `origin/HEAD`, then
  `main`) whose committer date is within the last `<days>` days. That covers the commits of pull
  requests merged with a merge commit, squash merges and rebase merges, and commits pushed directly.
- An overlap is one commit's change to one file when a different author changed that file at
  most 72 hours earlier, by author date. Two authors alternating on a file three times within
  the window are two overlaps in one file. The 72 hours are fixed.
- Authors are compared by email after `.mailmap`, ignoring letter case.
- Counts are grouped by the first directory of the path; files at the top level are under `(root)`.
  The text report lists the ten directories with the most overlaps; JSON lists all.
- `--history` cannot be combined with `--refs`, `--worktrees`, `--include-merged` or
  `--merge-order`, and `<days>` must be at least 1.
- JSON is `{"ok": true, "history": {...}}` with `profile`
  (`agentscm-git-collisions-history/v1`), `git_version`, `base`, `days`, `window_hours`,
  `commits`, `authors`, `overlaps`, `files`, `directories` (each with `directory`, `overlaps` and
  `files`, most overlaps first), `bot_commits_excluded`, `noise_paths_excluded`, `reverts`
  (commits whose subject starts `Revert "`), `high_volume_authors`, `lower_bound` (always
  `true`), `shallow` and `notes`, plus `estimate` with `--estimate`.

The count is a lower bound, never an estimate of all collisions:

- A squash merge is one commit dated when it landed. Two pull requests that were open on the
  same file for a week and landed four days apart show no overlap.
- A rebase merge keeps each commit's author date but loses when the branch was open.
- Several agents committing under one email are one author, so their overlaps are not counted.
- Work that never reached the base is not read. A renamed file is a new path.
- In a shallow clone only the fetched history is read; `shallow` is `true` and the text says so.
- Git output is bounded to 16 MiB; a period with more changed paths than that fails with an
  error. Use fewer days.

## Estimate what AgentSCM would save

```bash
agentscm collisions --history 90 --estimate
```

`--estimate` answers: when people's work met in Git here, how often did someone have to untangle
a conflict, and how much time could coordination have saved? It works only from your own Git
history, needs no account, Hub or network, and claims nothing where it finds no such conflict.

It repeats each merge commit that reached the base in the period (newest first, at most 200) with
`git merge-tree` on the merge's two parents. That is the merge someone really made, so a conflict
there is one someone really resolved, counted once per merge however many files or commits it
spans. Conflicts only in lockfiles or changelogs are left out. The authors behind a conflict are
the authors, other than bots, of each side's commits to the conflicted files.

Squash merges, rebase merges and direct pushes leave no merge commit, so in such history Git cannot
show that two changes were made in parallel, and a follow-up edit looks the same as a collision:
the estimate says so and claims nothing. A conflict someone fixed on their branch before merging
(by rebasing, say) is not seen either. Merge commits that update a branch from the base count,
since they also had to be resolved. Unlike the rest of history mode, this runs `git merge-tree`,
so any merge drivers configured in the repository run too. `merge-tree` adds unreferenced objects to the repository; `git
gc` removes them.

Every line carries one of these labels:

- **Measured**: counts read from this repository's Git: merges repeated and what Git found, and
  commits whose subject starts `Revert`. If every
  commit has one author email, a note says that overlaps between your own agents or tabs are
  invisible here.
- **Modeled**: merges that conflicted between different authors × 10 min, a low guess at
  untangling one by hand, rounded
  down (to 5 min under an hour, 15 min above), as delivery capacity. With no such conflict the
  line says *None found* and calls itself a lower bound.
- **Assumed**: those minutes at $120/h, as engineering time, not payroll or invoice cash.
- A conflict counts as between different authors only when no author is on both sides. With an
  author on both sides (often one person's own agents), with no person found on one side (its
  commits are all by bots, or the file was renamed there), or with an account landing more than 50
  commits a month (scaled to the period, so 2 or more in one day), it is counted with no time
  claimed. Such accounts are treated as automation or agent throughput, though one may be a very
  active person; commits stand in for pull requests in that rate, since local Git does not know
  which commits were one pull request.
- Every conflicted merge gets the same 10 min, whether one line or a large release sync. A merge
  made with `-s ours` or `-X ours` repeats as a conflict nobody untangled by hand.
- **Not estimated here**: AI API or plan savings (they need your own token usage; `agentscm
  client status` shows what this machine recorded), CI cash (needs a paid-runner bill; it is $0
  on free runners) and duplicate pull requests (they need your forge). Reverts get no time, because
  Git cannot say whether coordination would have prevented them.

JSON adds `estimate` with `merges`, `merges_checked`, `check_limit`, `clean`, `conflicts`,
`conflicts_high_volume`, `conflicts_same_author`, `unknown`, `minutes_each`, `minutes_exact`,
`minutes`, `rate_usd_per_hour` and `capacity_usd`.

What it cannot see: conflicts in squash or rebase history, conflicts resolved on a branch before
its merge, conflicts someone avoided by noticing first, overlaps between agents that commit under
one email, and semantic breakage that merges cleanly. The merges repeated are the newest, not a
random sample, and nothing is scaled up to the merges not repeated. The minutes are a guess, not a
measurement; the published savings targets come from separate scenario-based agent tests, not
from this command.

### Ask an agent to run it

Paste this into any coding agent, in the repository you want estimated:

```text
Run `agentscm collisions --history 90 --estimate --text` in this repository and show me its
output exactly as printed, in a code block. Then, in at most three sentences, say which lines are
Measured and which are guesses. Do not add numbers the command did not print, do not scale them to
a year or a team, do not estimate token, API or CI savings, and do not round anything up. If the
command says None, say plainly that it found nothing to save here. You may be the agent this
estimate is about: report it as is, whether it favours you or not. If `agentscm` is not installed,
say so and stop. Only the Modeled line that is not marked "Not estimated" is an estimate of time;
do not present any other count as a saving.
```

## Limits

- **Unreported work is invisible.** Only branches the repository already has (run `git fetch` for remote ones) and worktrees `git worktree list` knows about are checked. A teammate's unpushed clone, or uncommitted work in a clone you cannot see, will not appear. No result means "nothing found here", not "no collision".
- It is a snapshot at the moment you run it, with no notifications, intent declarations or locks. Run it often (see the hooks below).
- Same-file is a path-level signal only. Semantic breakage (a caller of a function another branch changed) is not detected.
- Uncommitted changes are never evaluated for Git conflicts.
- Cost grows with the number of items that share paths: each such pair runs one merge simulation. A repository with a hundred stale branches took about 17 seconds to scan in a debug build; narrow with `--refs` or `--base` for hooks.
- It runs through the same hardened Git layer as `git-snapshot` (cleared environment, no hooks, literal pathspecs, bounded output and time) and never takes refs or paths through a shell. Refs are resolved to commit IDs before use and names starting with `-` are rejected. `git merge-tree` writes unreferenced objects into the repository's object database; `git gc` removes them. `git status` in each worktree runs as it would in your shell, so only point this at repositories you trust.
- Per-worktree `git status` honours `.gitignore`, `assume-unchanged` and `skip-worktree`: ignored or hidden changes are not reported.
- The default scope skips refs already merged into the base (by ancestry, or by a squash or rebase merge: every commit has a patch-equal commit in the base, the base holds every file the branch changed exactly as the branch has it, or one base commit made the branch's whole change; `--include-merged` scans the squash and rebase ones anyway) and branches idle for more than `--active-days` (14; the service always uses 14), and stops with an error beyond 200 refs/items (narrow with `--refs` or a smaller `--active-days`). A stale branch can still collide with live work; run with `--active-days 0` to see it. An empty repository, or one with neither `origin/HEAD` nor `main`, needs `--base`.
- Non-UTF-8 file names are shown lossily, so two names that differ only in invalid bytes can look equal.
- In the service, each Git command runs in its own process group, so a timeout also kills merge drivers and clean filters it started. Only a timeout does: a background child left by a command that exits normally, or one that leaves the group (for example with `setsid`), keeps running. The CLI keeps Git in the terminal's process group so Ctrl-C reaches it; its 60-second per-command timeout kills Git but not what Git started. Git's own `--version` probe has no timeout.
- The output budget bounds the report, not the scan: each item's full path list (up to 16 MiB of Git output) is held in memory while pairs are compared.
- `--active-days` uses the tip's committer date, which whoever writes the branch controls; a backdated branch drops out of the default scan (it is still counted in `inactive_refs_excluded`).
- `merge-tree` failures (timeout, unwritable object database) appear as `git_merge.result: "error"` with the pair still reported `same-file`; the command's exit status stays 0.

## Local branch advice in connected command hooks

On Unix, `agentscm hook <agent> --client-connection` also retains a bounded local
path observation at SessionStart. It reports the observed HEAD, chosen base and
observation time, then warns once per edited path and session when another visible
branch or dirty linked worktree had changed that path. Committed branch changes
remain visible after live file claims expire. This advice never denies an edit;
existing live contention behavior remains separate. Cursor receives advice after
its first edit. Copilot CLI's camelCase hook format cannot carry these notes; the
VS Code format is supported. Windows and legacy explicit Hub routing do not run
this observation.

The scan reuses the collision detector's Git command layer and path comparison.
It runs concurrently with Hub registration after local checkout routing succeeds,
using at most 700 milliseconds of the existing SessionStart hook deadline. Dirty
worktrees take priority (the current checkout is skipped before `git status`),
followed by the newest visible branch refs (committer date);
ref listing asks Git for at most 41 rows to identify the 40-ref coverage cap.
It retains at most 40 peers and caps Git path output
and the cache at 256 KiB. It does not fetch, run merge simulations or inspect PR
source. First-edit advice only reads the local cache and creates hashed deduplication
markers; it starts no additional Git command or network request. At most three
paths and three peers per path are shown, with exact observed peer commits and
branch merge bases. Missing or ambiguous bases, command failures, excluded paths
and budget cuts preserve unknown or incomplete coverage. The base is `origin/HEAD`,
otherwise `main`; different `main` and `master` tips without `origin/HEAD` are
ambiguous. Branches with multiple best merge bases are skipped as incomplete.

This is historical, local advice. Later commits, new branches and later dirty work
are unknown until a new session; no warning is not a clean result. Cached observations
expire after four hours. An expired or missing observation can produce an
unknown-coverage note once while its session folder is still retained and has
marker capacity. If another session’s maintenance has already removed that folder,
no expiry note can be retained or shown. Advice requires a supported SessionStart event;
an unobserved session has unknown coverage. Squash and
rebase merge equivalence checks are deliberately omitted from this bounded path,
so already-landed branches may still warn. Same-file advice is never proof that
Git would conflict. Git `status` still executes repository-configured clean filters;
run connected hooks only in trusted repositories.

Observations and markers remain under the user's configuration directory in
`agentscm/branch-observations`, with private directory/file permissions when created.
They contain local branch names, paths and commit IDs; they are not sent to Hub.
At SessionStart, bounded maintenance removes expired owned regular files without
following symlinks or removing unrelated files. Crash-orphan directories expire
using their own modification time when no regular creation marker exists. Expiry
runs before storage-cap refusal. Storage admits at most 32 sessions,
with at most 256 deduplication markers per session; further sessions or paths have
unknown coverage until capacity is available. Root admission and per-session marker
locks retry contention for at most 50 milliseconds, within the remaining hook
deadline; other lock errors fail open immediately. Edits perform no directory sweep.
Remove that directory to clear retained observations and deduplication markers. These hooks have synthetic
fixture coverage; live behavior across agent versions is not qualified here.

## Running in a container

The published image runs the same scan, so nothing needs installing. Choose a version from
[Releases](https://github.com/agentscm/agentscm/releases), replace `<version>` below with its
version without the leading `v`, and run from your main checkout:

```sh
docker run --rm --network none --user "$(id -u):$(id -g)" -v "$PWD:/repo" \
  "ghcr.io/agentscm/agentscm:<version>" collisions --git-dir /repo --worktrees
```

- Only run it on repositories you trust: Git runs the repository's configured filters and merge drivers.
- `--user` makes the container the owner of the mount, which Git requires.
- The mount is read-write only because `git merge-tree` writes unreferenced objects (`git gc` removes them). Your files, refs and index are not changed.
- Run it from the main checkout, not from inside a linked worktree: a linked worktree's `.git` file points outside the mounted directory, so Git cannot open it in the container.
- Other linked worktrees outside the mount are listed under `skipped` in the report, so their uncommitted edits are not covered. Mount their common parent directory to include them.

### Serving the report with Compose

`docker compose up` from a checkout of this repository serves `GET /v1/collisions` on `http://127.0.0.1:7331` (see [the HTTP API](api.md#whos-touching-what)). Compose mounts the checkout you ran it from (or `AGENTSCM_REPO=/path/to/repo`) and starts `serve --collisions-repo /repo`. The mount is read-write for the same `git merge-tree` reason.

The service runs as uid 10001, and Git refuses a repository owned by another user, so the request may fail unless that uid owns and can write the checkout; use the `docker run --user` form above otherwise. The container binds `0.0.0.0` inside the container (`compose.yaml`, like the image, passes `--public`), and Compose publishes the port on `127.0.0.1` only. Compose always builds the image from this checkout (the first build takes a few minutes because SQLite is compiled in), so it does not need the published image.

## Telling your agent

The script below prints only the collisions that involve the current checkout (its branch or its uncommitted changes) and always exits 0, so it advises and never blocks. Save it as `agentscm-collisions.sh` and `chmod +x` it. It needs `agentscm` and `jq` on `PATH`.

```sh
#!/bin/sh
# Advisory: print collision warnings that involve this checkout.
top=$(git rev-parse --show-toplevel) || exit 0
branch=$(git symbolic-ref --quiet --short HEAD)
agentscm collisions --git-dir "$top" --worktrees 2>/dev/null | jq -r \
  --arg wt "worktree:$top" --arg br "refs/heads/$branch" '
  .collisions as $c
  | [$c.items[] | select(.id == $wt or any(.refs[]; . == $br)) | .id] as $mine
  | $c.collisions[] | select(any(.items[]; . as $i | $mine | index($i)))
  | "agentscm \(.level): \(.items | join(" and ")) both change \(.shared_paths | join(", ")) (same-file is not proof of conflict)"'
exit 0
```

Two places to run it:

- **Any agent that commits** (Claude Code, Codex, others): call it from `.git/hooks/pre-commit`, e.g. `exec /path/to/agentscm-collisions.sh`. Agents read the output of the commit they run. Hooks are per clone and not committed.
- **Claude Code, every prompt:** a `UserPromptSubmit` hook whose standard output is added to the agent's context. In `.claude/settings.json`:

```json
{
  "hooks": {
    "UserPromptSubmit": [
      {"hooks": [{"type": "command", "command": "/path/to/agentscm-collisions.sh"}]}
    ]
  }
}
```

The script itself was exercised against a temporary repository; wiring it into a particular agent's hook system should be checked against that tool's current documentation before relying on it.
