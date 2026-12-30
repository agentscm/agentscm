---
title: "Native CLI reference"
---

# Native CLI reference

> **Experimental.** The native ledger commands below are not part of the main path, may change without migration, and have had limited testing. See the advanced index. Start with the [README](../../README.md), [setup guide](../setup-guide.md) and [this computer's controls](../connect-this-computer.md) for everyday setup, sign-in and inspection; the collision, who holds a file and Hub guides cover coordination commands.

`agentscm --help` (and `agentscm help`) lists only the core commands, in groups: `quickstart`, `update`, `uninstall`, `login`, `hub login`, `hub whoami`, `client setup`, `client remove`, `client doctor`, `cloud init` and `client status`. `agentscm help --all` lists the remaining visible commands, such as `serve`, `hub`, `client`, `work`, `savings`, `collisions` and `autopsy`. Plumbing subcommands (such as `hook`, `intent`, `promise`, `client-plugin`, `client mcp`, `client reporting`, `client connect-uri`, `hub github`, `hub connections`, `hub cloud-token` and `hub auto-connect`) and most native and experimental commands are hidden from general help, among them `attached-worktree`, `agent-task`, `skill`, `skill-workflow`, `pipeline`, `continuation`, `operating-policy`, `git-export`, `git-snapshot`, `init`, `files`, `approve`, `workspace`, `sync` and the `check-*` commands (and `change-capture` in experimental builds; releases list it, with only its [released subcommands](#change-capture-experimental-unix)). All of them keep working by name, and `agentscm COMMAND --help` prints any command's usage, where the experimental ones are marked "[experimental]". `workflow`, `recovery`, `team` and `package-native` are internal commands, as is the `git-remote-credential` helper. `setup` is a contributor helper, documented in native installation helper. The trusted-local task-workspace entry through `workflow` is documented below; the other internal commands are not documented here.

## Commands

Every command accepts `--data-dir`; its default is `.agentscm`. The global `--no-telemetry` flag disables product usage telemetry for that invocation. Most commands print one JSON value on standard output on success, and one JSON value (`{"ok":false,"error":...,"error_kind":...}`) on standard error with a nonzero exit on failure. When standard error is a terminal, a failure is one plain `error: ...` line instead, without `error_kind`; a failure that came from the Hub also carries `code`, `retryable`, `recovery` and `correlation_id` in the JSON form, and the plain line adds the recovery and `ref cor_...` (see Hub errors); scripts and agents that read standard error through a pipe keep the JSON. A usage error (an unknown flag or a missing argument) is never JSON: it prints the parser's plain usage text, and exits 2 (1 for the Stop hook), whether or not standard error is a terminal. The exceptions are:

- `--help` and `--version` print plain text.
- `serve`, `hub serve` and `team serve` print nothing on standard output; they log to standard error.
- `login` and `hub` subcommands are text-oriented: `login` (`agentscm login` and `agentscm hub login`), `logout`, `sessions remove`, `token revoke`, `cloud-token revoke`, `connections outbound` and `connections add-repo` report on standard error; `token create` and `cloud-token create` print only the secret on standard output; `sessions list`, `token list`, `cloud-token list`, `connections list` and `connections refresh` print text lines; `github setup` prints only the setup URL.
- `hub publish` and `hub slack` print a multi-line JSON value; `hub publish` on an incomplete or rejected publication also exits nonzero.
- `intent` is retired and only says what replaced it: run by hand it fails with that message; installed as a hook (`--hook`) it exits 0, never blocks an edit, and tells the agent at session start to run `agentscm client setup`. See who holds a file.
- `setup` reports its errors as a structured JSON object.
- `deployed` prints one plain line saying what it recorded.
- `hook` reads an agent's hook JSON on standard input and prints that agent's reply; it always exits 0, even on usage errors, and prints a valid "no information" reply when the hub cannot be consulted. `init-repo` prints one line per file and asks before writing (`d` or `--diff` shows the diff; colored on a terminal unless `NO_COLOR` is set); without a terminal it needs `--yes` or `--dry-run`. See [supported agents](../agents.md).
- `quickstart` and `uninstall` are guided and print plain text. Without a terminal they need `--yes`; otherwise they refuse and list their flags. `uninstall` exits nonzero when it could not undo something, and keeps its record of it.

### `savings`

```sh
agentscm savings [--window 24h|7d|30d] [--explain] [--json]
agentscm savings --compare [--window 24h|7d|30d] [--logs DIR] [--hub] [--json]
```

Reads what AgentSCM recorded on this computer; `--compare` reads local agent transcripts (and, with `--hub` or when local transcripts are empty on a connected checkout, repository Work usage insights from the configured Hub). No model is called. See Savings on this computer.

### `login`

```sh
agentscm login [--hub-url URL] [--provider github|gitlab] [--device] [--no-auto-connect]
```

Signs in to a Hub in your browser (or via device code with `--device`, which is automatic over SSH or without a display) and saves the session for token and client commands. Top-level `agentscm login` resolves the Hub URL from `--hub-url` (alias `--hub`), then `AGENTSCM_HUB`, then `https://app.agentscm.ai`. (`agentscm hub login [--hub URL]` resolves `--hub`, then `AGENTSCM_HUB`, then the single saved Hub.) Pass `--no-auto-connect` to keep agents from connecting new checkouts to this Hub automatically.

### `update`

`agentscm update` checks GitHub Releases immediately for a newer plain stable SemVer release on the five supported targets (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `x86_64-pc-windows-msvc`), verifies `SHA256SUMS.sig` with Ed25519 against the compiled-in release public key plus the binary SHA-256 checksum, installs `agentscm-<version>` in `~/.agentscm/bin` (`%USERPROFILE%\.agentscm\bin` on Windows), updates the `agentscm` symlink or `agentscm.exe` copy without moving backwards or replacing a `+dev` or custom binary, prunes older auto-managed binaries, refreshes installed user-scope agent integrations on macOS and Linux, schedules macOS resident handoff when applicable, and prints one JSON summary (`status`: `"updated"`, `"updated_locked"` when Windows `agentscm.exe` is locked in use, or `"up_to_date"`). It bypasses the automatic check interval, `AGENTSCM_NO_AUTO_UPDATE=1`, and `client service auto-update off`, and refuses development/commit builds or executables outside `~/.agentscm/bin` with `error_kind: "invalid"`. See [versions and upgrades](../install.md#versions-and-upgrades).

### `continuity` (experimental, Unix)

`start`, `status`, `check`, `draft`, `cancel-draft`, `revalidate` and `delete` retain
private preparation for an ordinary Git checkout through a GitHub or GitLab
disconnection. `check` executes only an explicit local command; its receipt is
caller asserted. A saved publication draft fixes the commit, base and PR/MR text.
`revalidate --live --draft ID` makes a bounded read through the saved Hub connection;
an unavailable or changed remote remains an explicit gap. No command fetches,
pushes, creates a PR/MR or grants approval. See continuity preparation
and `agentscm continuity --help` for usage and limits.

### `walkthrough` (experimental, Unix; local review packets cross-platform)

`agentscm walkthrough map` has three deterministic local modes over committed Git objects (none calls a model):

- **Round-1 review packet** (all builds, including thin CLI and Windows):
  `agentscm walkthrough map --root PATH --review-packet [--base REF] [--head REF] [--max-diff-bytes BYTES] [--verified-check CMD]... [--parent-model MODEL] [--allow-tier-upgrade]`
  emits a standalone `local_round1_review_packet` JSON without any repository-local helper script. `--base` defaults to the first resolving commit among `origin/main`, `main`, `origin/master`, or `master` (diffed from `git merge-base <base> <head>`); `--head` defaults to `HEAD`; `--max-diff-bytes` caps the non-test diff at `45000` UTF-8 bytes by default; repeatable `--verified-check` records attested check commands in `verified_checks` and `packet_input_sha256`. Non-test text diffs try whole-function `-W` per file, fall back per file to `-U12`, and retry all non-test text files at `-U3` before truncating, recording the active mode in `diff_context` (`"W"`, `"U12"`, or `"U3"`). Returns `"decision": "ScopedPacket"` (`packet_truncated: false`) when the non-test diff fits within budget under 800 changed lines with no sensitive paths or transitive sensitive callers, and escalates to `"decision": "FullReviewRequired"` on sensitive paths, transitive sensitive callers (or truncated caller search), `>=800` non-test changed lines, or diff truncation (`packet_truncated: true`, listing `omitted_files`).
- **Round-2+ fix-range delta packet** (all builds, including thin CLI and Windows):
  `agentscm walkthrough map --root PATH --delta-from PREV_COMMIT [--head REF] [--prior-findings-json FILE] [--test-exit-code CODE] [--tests-ran COUNT] [--require-clean] [--expected-input-sha256 HEX] [--parent-model MODEL] [--allow-tier-upgrade]`
  emits a standalone `local_delta_review_packet` JSON (`--head` defaults to `HEAD`). Passing `--prior-findings-json FILE` (`[]` when empty, `<=1 MiB`) and `--test-exit-code 0 --tests-ran >=1` emits `"decision": "ScopedDelta"` for modified Rust/TS/JS/Python files (`<=20` files, `<=250` changed lines, `<=30%` diff ratio, `<=64 KiB` packet), escalating to `"FullReviewRequired"` on missing/failed receipts, non-ancestor/merge ranges, dirty working trees under `--require-clean`, input digest mismatch, sensitive paths or transitive sensitive callers, shared type/trait or public signature edits, or unparseable/binary changes.
- **Explorer source map** (Unix builds with `hub-server`):
  `agentscm walkthrough map --root PATH --repository NAMESPACE --base FULL_COMMIT --head FULL_COMMIT [--current-head FULL_COMMIT] [--filter-payloads | --payload-report]`
  emits a bounded Git source map without opening a walkthrough store or reading capture evidence (targeting 4 KiB with an 8 KiB hard ceiling including the newline, preserving exact source identities, source applicability, and separate discovery/display omissions). Pass `--filter-payloads` to substitute binary diffs, generated artifacts, and `>8192`-byte lockfiles with inspection markers while keeping source, schemas, migrations, security paths, and non-NUL lossy UTF-8 text intact (falling back to non-`--binary` diff if `--binary` exceeds the 16 MiB bound), or `--payload-report` to compare raw/filtered `git diff` and actual `walkthrough map` byte/`Estimated` (`bytes / 4`) token footprints without logging source or binary contents (`ReviewController` row inputs are not traced from `git diff`).

Source remains available through ordinary read/search/diff tools beyond any packet. See `init-repo` below for `--parent-model` / `.agentscm/model-policy.toml` budget rules on `--review-packet` and `--delta-from`, and change walkthroughs for preview ranges, limits and the separate authored `create`, `list`, `show`, `context` and `source` commands (Unix with `hub-server`).

### `promise` (experimental)

`agentscm promise list [--limit N] [--after ID]`, `show ID`, and
`history ID [--limit N] [--before-version N]` read versions visible to the current Workspace
agent token. `agentscm promise propose --request FILE` and `report --request FILE` submit strict
`PromiseInputV1` JSON; `--request -` reads standard input. Proposals and reports are advisory,
not owner amendments or verified evidence. See Living Promises.

### `digest` (experimental)

`agentscm digest show [--days N] [--json]` prints the current token's person's unfinished Work
that has been quiet for three days or more, with whether a pull request from its branch merged,
and the repository's paths and pairs of people with repeated collisions over the last `N` days
(1 to 31, default 7). Missing history is reported as unknown, not zero. `agentscm digest settings
[--json]` prints whether weekly delivery is on for the repository and for you. `enable` and
`disable` switch the repository's weekly delivery and need a repository admin or Hub admin;
`opt-out` and `opt-in` switch your own. See
the digest.

### `work`

`agentscm work intent WORK_ID` reads recorded purpose, latest decisions, next action, blocker, structured prerequisites, scope, branch, PR links and retained issue context. The versioned JSON labels third-party data and reports truncation, unknown history and claim/provider freshness separately. It changes no claims, delivery cursors or provider state. See recorded intent for bounds and missing-context behavior.

`agentscm work overview` and `agentscm work briefing` include bounded `planned_issues` separately from Work: `unclaimed`, historical `linked` relationships and `linkage_unknown`, with coverage, freshness and capture-time timestamps. The `agentscm_work_overview` MCP tool, and `GET /v1/hub/standup/overview?stages=1`, also list `unclaimed_pulls`: stored open pull requests no listed Work claims; the CLI does not request them. Missing or stale planning evidence remains unknown. GitHub discovery is bounded to three pages/300 raw rows; GitLab discovery is unsupported. Link absence is checked independently of the displayed Work page, through at most 1,000 durable Work rows. See planned issues and native Work.

Before a native start, run `agentscm work preflight --request start.json` and inspect `issue_advice`. Exact references in caller text (`#42`, `acme/widgets#42` or its canonical HTTPS issue URL) are advice, with at most 20 candidates; there is no fuzzy matching or automatic assignment. Add an explicit `issue_choice` to the start request: `link` with a stable issue identity, `new_issue` with a title, or `none_applies` with a reason. Naming a new issue creates no forge issue. Omitted or `not_provided` choices stay unassessed for compatibility and do not refuse admission.

`agentscm work issue-link-set --request link.json` links existing native Work later; `--request -` (the default) reads standard input. The strict request includes `work_id`, `operation_id`, `generation`, `session`, `expected_updated_seq` and required `link`:

```json
{
  "work_id":"wrk_0123456789abcdef0123456789abcdef",
  "operation_id":"link-issue-42",
  "generation":1,
  "session":"lead-session",
  "expected_updated_seq":91,
  "link":{"provider":"github","host":"github.com","repository_id":101,"number":42}
}
```

Use the current lead's session and inspected fences; the target must match the authenticated stable repository. Explicit `link:null` removes the caller assertion. Retry the exact operation after an uncertain result; its response separates the original receipt from current Work. Later linkage preserves Work identity, native request key and immutable initial choice, and proves no execution or provider approval.

`agentscm work start` and `agentscm work checkpoint` read strict JSON requests from a file or
standard input. To name or describe active Work without a JSON request, run
`agentscm work checkpoint --work ID --title TEXT --description TEXT` (either text may be left out);
it keeps the Work's scope, last summary, sources, next action and relations. Checkpoint `source_refs` accept repository paths, commit identities, Work
identities, declared captured-event metadata and exact prior versions of the checkpoint's own Work:

```json
[
  {"kind":"captured_event","session_id":"session-1","event_id":"message:42"},
  {"kind":"prior_work_version","work_id":"wrk_0123456789abcdef0123456789abcdef","event_seq":91}
]
```

Captured-event identities are declarations; the CLI and Hub do not fetch or verify a conversation
body. A prior-Work version can explicitly identify the checkpoint being corrected or superseded.
The Hub requires that exact same-Work version to exist when first recording the checkpoint, while
an exact operation replay continues to return its original receipt. See stand-up and handover.

```sh
agentscm work transitions --request batch.json
```

`agentscm work transitions` applies a strict
`{"session": …, "items": [...]}` batch of up to 25 transitions (`release`, `complete`, `abandon`,
`supersede`, `reopen` or `prune_participants`) in order, each in its own transaction,
and prints one outcome per item: `applied`, `replayed`, `conflict`, `refused` (with a `code` and a
`retry` instruction) or `unavailable`. It exits non-zero when any item was not applied; earlier
items stay applied, and sending the same batch again is safe. A `prune_participants` transition
with `participants` (`token` and `session`), for the Work's owner or a Hub administrator, removes
those non-lead participants so a full Work can be resumed or reopened.

### `why`

`agentscm why <commit | path | path:line>` asks the Hub which Work produced a commit or a file,
and prints its description, outcome and decision checkpoints as JSON. A commit is anything
`git rev-parse` resolves to a full SHA. For `path:line`, local `git blame` names the commit that
last changed that line; for a path, `git log` names its newest commits (`--commits`, default 5,
at most 20). Each commit is asked about together with the merge that brought it into `HEAD`:
the oldest merge on `HEAD`'s first-parent line that descends from it, not a merge of `main`
into the branch, because the Hub knows pull requests by their merge and head commits. On
squash-merge history the blamed commit is already the merge commit. The path is asked about
too, relative to the repository root, so `.` and absolute paths work and the root itself asks
only about commits; its answer lists Work whose declared scope covers it. An answer with
`known: false` means the Hub has no Work recorded for that commit or path: a commit merged
without a linked Work, or history the Hub never saw, stays unknown. A line that is not
committed yet names no commit.

### `deployed`

`agentscm deployed --env NAME [--commit REV] [--status success|failure|in_progress] [--url URL]`
tells the Hub that a commit (default `HEAD`) is live in an environment. The Hub records the
deployment on GitHub or GitLab with the credential it holds for the repository, so the command
needs no forge token; it signs in to the Hub like the other client commands
(`AGENTSCM_HUB_URL` with `AGENTSCM_HUB_TOKEN` or `AGENTSCM_HUB_TOKEN_FILE` on a machine with no
client setup). The token's
repository must match the checkout's `origin`. A repeat for the same commit, environment and
status writes nothing. See record a deployment from a script.

### `land` (Unix)

`agentscm land [--root PATH] [--base REF] [--remote NAME] [--strategy auto|rebase|merge] [--branch NAME] [--expect-head SHA] [--work-id ID] [--check CMD] [--require-check] [--allow-unsigned] [--no-push] [--dry-run] [--max-retries N] [--lock-ttl-secs N] [--timeout-secs N] [--recover [--ack-interrupted]] [--json|--text]`
deterministically integrates the current feature branch onto the fetched target base outside the
model loop (requires Git `>= 2.40`). It serializes per repository via an OS flock
(`<git_common_dir>/agentscm/land/repo.lock`, with `--lock-ttl-secs` metadata and `--timeout-secs`
overall budget), refuses bare repositories, detached `HEAD`, protected branches (`main`, `master`,
and the base branch), active Git sequencers, unmerged index paths, diverged remotes, and unresolved
recovery journals. It never passes `--force` or `--force-with-lease`: `--strategy auto` (default)
replays unpushed single-parent commits via `git merge-tree --write-tree --merge-base=` +
`git commit-tree` and creates a fast-forwardable 2-parent merge commit when the branch is already
pushed or contains merge commits; `--strategy rebase` fails closed on pushed branches or merge
commits. Pushes honor configured `pre-push` hooks (local plumbing commands isolate `core.hooksPath`).
Configured `commit.gpgsign=true` passes `-S` to `git commit-tree` and fails closed unless
`--allow-unsigned` is supplied. Candidate checks run inside a private `0o700` materialized checkout
(`gate.sh fast-stop --files` when present plus `--check` or `AGENTSCM_FAST_STOP_CMD`) with a
`(tree, check_spec)` pass cache; absent checks report `passed: null` (`none_configured` or
`no_changed_files`) unless `--require-check` is set. `--dry-run` fetches and verifies in the
object DB and temporary checkout without modifying `HEAD`, index, working tree, journal, cache, or
remote. When both sides of a conflict only add to each other in a language the AST merge supports,
`land` combines them and keeps the result only if the merged tree then runs and passes at least one
test (`--check`, or the check the Stop gate would pick); the receipt lists the files in
`auto_merged_paths`. Every other conflict, and every check failure, leaves the checkout untouched
with a redacted, bounded (`<=600` token) manifest. `land` pushes the feature branch and never the
base: `pushed_ref` and the `target:` line of `--text` name both. Local landing uses a `0o600` per-worktree journal
(`<git_dir>/agentscm/land/journal.json`), CAS `git update-ref --no-deref`, and partial index plus
streaming atomic worktree reconciliation covering all changed paths (including base-only updates and
file/directory transitions) without touching unrelated staged, unstaged, or untracked work.
Interrupted refreshes require `agentscm land --recover` (with `--ack-interrupted` to report any
mismatch or blocked paths and clear the journal). Smudge/LFS filters are out of scope in Slice 1.


### `change-capture` (experimental, Unix)

The released CLI has only `opt-out`, `opt-in`, `set-mode`, `unconfigure` and `forget` (from
0.22.0). `opt-out` and `opt-in` stop and resume sharing your own conversations in the checkout's
repository. The other commands below are experimental and not released.

After `agentscm client connect` has saved a write-capable connection for a checkout, configure its
Claude Code capture hooks once:

```sh
agentscm change-capture configure \
  --root /absolute/repository \
  --spool /absolute/private/spool \
  --worktree-id checkout_example \
  --base-ref origin/main \
  --setup-digest 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef \
  --capture-mode metadata-only \
  --max-spool-records 4096 \
  --max-spool-bytes 67108864 \
  --max-artifact-bytes 16777216 \
  --action-rule Bash=execution:partial:process_exit_code \
  --action-rule Write=execution:unknown:unverified \
  --recipe-file /absolute/private/test-recipe.json
```

A recipe file is private mode-0600 JSON with `id`, an absolute-executable `argv`, `coverage`,
`timeout_seconds` and `max_output_bytes`. Configuration accepts at most 16 distinct recipe ids and
digests and requires at least 48 private spool records and 65536 total spool bytes when a recipe is
configured. On `SessionStart`, the hook supplies bounded guidance containing the exact absolute
`agentscm change-capture run-recipe --id ...` invocation. The managed command accepts no command,
source, Work, generation or result overrides; it requires Claude's child-session marker and session
identity, the configured repository root as its current directory, and an exact current authorized
target before it starts the child. It clears the child environment and restores only the bounded
local execution allowlist described in the capture guide. Its real child exit status determines a
caller-asserted configured-check result. Ordinary direct Bash remains an execution with unknown
verification. The Hub does not provide a trusted recipe registry or independent assurance.
SIGINT and SIGTERM cancel and reap the runner's owned child process group and retain an incomplete
receipt. A hard kill or process crash can leave only the already-durable start; it does not turn
that invocation into a passing result or authorize an automatic rerun. The retained uncertainty
fences the same Work, checkout and recipe across session, generation, source and setup changes.
After verifying that the same local host has rebooted, run the same visible command with
`reconcile-recipe` in place of `run-recipe`. Reconciliation records the original attempt as
incomplete with an unknown result before another run is allowed. A same-boot, foreign-host or
missing host/boot identity remains unresolved; the local runner does not claim general subprocess
containment.

Recipe execution and reconciliation serialize through one checkout-wide local lock for the
configured root, repository and worktree. A concurrent reconcile response reports
`reason: "checkout_in_use"` and `scope: "configured_checkout"`; this broader lock does not mean
the requested Work or recipe already has an attempt. Unresolved attempts remain separately fenced
by Work, checkout and recipe and continue to require current authorization.

The command preserves unrelated hooks. Each installed hook resolves the current authorized Work
and generation for its native session, appends to the private spool, then attempts bounded ordered
delivery through the saved connection. `metadata-only` is the default. `local-conversation` retains
selected visible bodies only in the spool; they are not placed in shared envelopes.
`shared-conversation` also redacts them (best effort) and uploads them to the Hub after it accepts
the event. Change an enabled binding's mode with `change-capture set-mode --root PATH --mode
metadata-only|local-conversation|shared-conversation`, which never touches the spool. `change-capture
conversation --work-id ID [--cursor C | --digest D | --delete D]` lists, prints or deletes shared
bodies (anyone who can read the repository while it shares agent conversations, otherwise the
author and Hub admins; only the author and Hub admins delete). See
sharing conversations.

Execution success is not a passing verification. An exact verification rule has the form
`Bash=verification:complete:process_exit_code:<lowercase-sha256>`. The local client reports
`passed` or `failed` only for an exact configured recipe match. The Hub retains that as a
caller-asserted claim; it does not have an independent recipe registry. Setup and recipe digests are
bounded identities and do not establish complete provenance. Read the shared projection without
changing Hub state with:

```sh
agentscm change-capture show --root /absolute/repository --work-id wrk_example
agentscm change-capture status --root /absolute/repository
agentscm change-capture inspect --spool /absolute/private/spool
agentscm change-capture export --spool /absolute/private/spool --destination /absolute/private/archive
agentscm change-capture reconcile-recipe --id RECIPE_ID
agentscm change-capture pending --spool /absolute/private/spool
agentscm change-capture deferred --spool /absolute/private/spool
agentscm change-capture quarantine --spool /absolute/private/spool
agentscm change-capture prune-quarantine --spool /absolute/private/spool OPAQUE_NAME
agentscm change-capture compact --spool /absolute/private/spool --limit 100
agentscm change-capture settings-recovery --root /absolute/repository
agentscm change-capture unconfigure --root /absolute/repository
agentscm change-capture forget --root /absolute/repository
```

At its configured limits, the spool reclaims accepted and expired records, then evicts the oldest eligible undelivered records with delivery-status tombstones and coalesced `local_retention_expired` gaps. Complete undelivered action pairs are evicted together. In-flight actions and quarantine are protected. If more room is needed, the spool reclaims unreferenced artifacts and old compaction receipts.

`inspect` is a bounded read-only view. It does not recover, clean, change modes, acquire mutation
authority, or make a copied spool resumable. `export` copies bounded local evidence to a new private
archive and likewise grants no authority; it refuses the export before creating the destination if
any source file exceeds the 64 MiB exact-hash limit. A checkout's first successful configuration retains the
exact v4 spool identity and namespace as its safety lineage. Later configuration may update rules,
recipes, setup and equal-or-larger limits only when that same identity is present, including after
an identity-preserving offline path move. Guarded identity checks refuse a replacement inode, legacy
or partial spool, namespace change, or lower limit before that guarded operation mutates capture
state. Live moves, restores, and replacements are unsupported; a change is detected when a guarded
path check observes it, rather than by continuous path containment. `unconfigure` removes the marked
hooks and disables new capture while retaining this lineage; configuring the same checkout against
a different spool is unavailable in this version. `forget` removes only a disabled checkout's
binding from the config so it can be set up again for another repository or Hub; it never deletes
the spool and prints its path. `unconfigure` and `forget` also work on a deleted checkout: pass its
absolute path as it was saved (symlinks in parent directories that still exist are resolved), and
`unconfigure` fails when no binding matches. `forget` also removes the `.git/info/exclude` lines
setup added for that checkout's settings file, unless another binding in the same repository still
uses them. `status` reports active, disabled, or paused state
and embeds the read-only inspection result. A disabled binding can still reconcile an already
retained uncertain recipe attempt when current authorization and the existing reboot proof allow
it; it cannot start a new recipe. At most 128 checkout lineages are retained in this local config;
disabled lineages are not silently evicted to make room.

`reconcile-recipe` looks up the retained attempt by recipe id under the Work that is currently
authorized for the native session. It does not require that recipe to remain in the current
configuration and never executes it. An uncertain attempt retained for a different Work remains
blocked and visible through inspection; the command does not redirect it to the current Work or
invent authorization for the historical Work.

Spool limits are stored with the checkout binding. `pending` excludes an outbox envelope only when
its regular acknowledgement marker contains the exact envelope digest. `compact` removes only
exactly acknowledged envelope bytes and retains bounded replay/conflict facts, provider usage and
completed action receipts. If a concurrent
settings writer or interrupted settings transaction leaves recovery material, `settings-recovery`
lists it. Restore one inspected displaced inode with `--restore TRANSACTION`; remove only unchanged
entries with `--prune-unchanged`. Reconcile an inspected crash plus late-editor write with
`--reconcile-changed TRANSACTION`; the command preserves the active settings and retained late
bytes, and later writes block again until another explicit reconciliation. Late editor writes are
retained and never pruned automatically. `quarantine` lists bounded invalid crash remnants, and
`prune-quarantine` deletes only exact opaque names copied from that listing.

`show` returns the same at-most-48-KiB projection as HTTP and MCP. It includes at most 16 retained
scope entries and 16 retained decision references; exact `scope_omitted` and
`source_refs_omitted` counts identify any trailing entries removed to fit the envelope. When
sessions reported setup it also carries up to 16 `session_setups` (model, effort and permission
mode per session) and `session_setups_omitted`.

`pending` shows shareable queued envelopes. `deferred` shows sanitized hooks that could not resolve
current authorized Work and will never be rewritten into an associated action. `observe`,
`import-claude` and `import-codex` are explicit local operations; run their `--help` before
supplying source, session and operation identities. See local change capture for privacy, source and
qualification limits. Real-host and complete integrated qualification remain pending.

### `attached-worktree` (experimental, Unix)

`attach`, `state`, `capture` and `refresh` retain the Git-authoritative source lifecycle described in the attached worktree guide. `preview` uses the shared bounded selector without consuming an operation ID. `bind-context` joins an existing Authority Change; `compare` checks source/target/context/policy/evidence; `prepare --operation-id ID` retains a fixed typed unlanded commit in an owned mirror. `publish-branch` uses the attachment's endpoint through Mirror's local/HTTPS transport, explicit credentials/trust and an exact expected-OID lease; `recover-branch` observes an uncertain push. `publish-pr` uses the existing authenticated Hub bridge (GitHub PR or GitLab MR; see the guide), with `--operation-id` naming the branch receipt and `--previous-publication` naming a prior PR association for continuation. `recover-pr --id ATTACHMENT --publication PUBLICATION_ID` only observes. Historical receipts do not imply current qualification. Run `agentscm attached-worktree COMMAND --help` for arguments.

`attached-worktree abandon-prepare --id ID --mirror PATH --operation-id PREPARE_ID` journals abandonment only before candidate construction and while the owned ref still equals the reserved parent. The original ID remains retained. Built/Verified candidates require explicit replay of the original prepare and cannot be published until Mirrored. See attached worktree recovery and limits.

```sh
agentscm --data-dir ./agentscm-data init

agentscm --data-dir ./agentscm-data checkpoint checkpoint.json
agentscm --data-dir ./agentscm-data files REVISION --limit 1000
agentscm --data-dir ./agentscm-data files REVISION --prefix src --contains parser --limit 1000
agentscm --data-dir ./agentscm-data stat REVISION path/to/file
agentscm --data-dir ./agentscm-data read REVISION path/to/file
agentscm --data-dir ./agentscm-data diff LEFT RIGHT --limit 1000
agentscm --data-dir ./agentscm-data history REVISION --limit 100

agentscm --data-dir ./agentscm-data start context.json
agentscm --data-dir ./agentscm-data show REPOSITORY_ID CHANGE_ID
agentscm --data-dir ./agentscm-data context EXPECTED_VERSION context.json
agentscm --data-dir ./agentscm-data review-context CONTEXT_DIGEST

agentscm --data-dir ./agentscm-data approve approval.json
agentscm --data-dir ./agentscm-data revoke APPROVAL_ID
agentscm --data-dir ./agentscm-data policy
agentscm --data-dir ./agentscm-data policy --advance EXPECTED_EPOCH
agentscm --data-dir ./agentscm-data target main
agentscm --data-dir ./agentscm-data integrate integration.json
agentscm --data-dir ./agentscm-data initialize-target initialize.json
agentscm --data-dir ./agentscm-data prepare-landing landing.json
agentscm --data-dir ./agentscm-data events --after 0 --limit 100
```

Use `-` or omit the input filename for JSON on standard input. A checkpoint request contains an optional parent and changes. File content is an array of byte values; `null` deletes a path.

`files` scans one immutable manifest page and returns entry metadata, `scanned`, `next` and `complete`. `--prefix PATH` and the literal, case-sensitive `--contains TEXT` filter that page after scanning it; search text must contain 1 to 1024 bytes. A filtered page can have no entries and still return `next`; save that JSON cursor string in a file and pass `--cursor FILE` until `next` is null. `stat` checks exact manifest membership without reading the file blob: `present` does not prove the blob is locally available, while `nonexistent` means the complete manifest has no such path. Missing source objects, denied/indeterminate reads and limits remain distinct failures with a typed top-level `error_kind` (in the JSON form). `read` retrieves the entry kind and content as `text` (a string, when the bytes are valid UTF-8) or `base64` (standard alphabet, otherwise); exactly one is present. `workflow inspect` diff entries use the same rule per side as `before_text`/`before_base64` and `after_text`/`after_base64`, omitted for an absent side.

```json
{
  "parent": null,
  "changes": [
    {"path": "README.md", "content": [104, 101, 108, 108, 111]}
  ]
}
```

`init` returns the immutable local repository identity. Start a change with a review context, then use the returned digest and generation in approvals. `show` displays the current context; `review-context` reads an exact historical one. Updating a context requires its expected generation and invalidates earlier approvals, even when source bytes are identical.

An approval is a local human administrative claim. It binds the repository/change, current change generation, protected target, exact revision, retained review-context SHA-256 digest, and policy epoch. It is not proof that a model or test ran. Unknown required inputs or capabilities and declared omissions prevent approval.

A context requiring `agentscm.checks.source-paths/v1` also needs a successful controller attempt for its exact subject before approval or integration. This built-in check reads declared source paths and checks their hashes; it does not execute candidate tests or a model. See checks and evidence for the recipe and attempt lifecycle.

`initialize-target` takes the `integrate` request shape with `expected_target` set to `null` and a change binding. It accepts a head with any number of parents, such as an imported snapshot head or the tip of a chain, after qualifying its complete source closure. It consumes the approval and journals an event with `kind` `initialize`. An existing target is rejected; there is no adoption or replacement. `integrate` still accepts only a parentless revision for an absent target.

`prepare-landing` builds the exact revision for landing offline work on a moved or existing target. The request carries a full review context for the work: its revision is `source_tip`, its base is `expected_target`, its target is `target`, and its `change_version` is the Change's current version plus one.

```json
{
  "operation_id": "prepare-1",
  "target": "main",
  "expected_target": {"revision": "TARGET_SHA256", "version": 1},
  "source_tip": "TIP_SHA256",
  "change_version": 2,
  "context": {"...": "full review context"}
}
```

The tip's first-parent chain must reach the expected target; otherwise the command fails with a conflict naming the diverged base, and nothing changes. It performs no three-way merge. It publishes a landing revision with parents `[target, source_tip]` and the tip's tree, qualifies its closure, and in one transaction checks that the target is unchanged, rebinds the context to the landing revision and advances the Change. A target that moved fails the check as a conflict. If the tip is the target or has the same tree, the result is `already_current`, nothing remains to land, and the Change is untouched. Otherwise the result is `prepared` with the landing `revision` and new Change state. It never approves or moves the target: approve the landing revision with the returned change version and context digest, then run `integrate` with `expected_target` set to the base. An approval for the source tip cannot authorize the landing revision. An identical retry returns the stored outcome; reusing an operation ID with different input, or one used by `integrate` or `initialize-target`, is a conflict.

The library also provides portable signed evidence and
installed policy assessment. These bounded interfaces assess
supplied records; authenticated installation, durable current-attempt admission,
retention enforcement and live execution qualification remain required.

```json
{
  "approval_id": "approval-1",
  "target": "main",
  "revision": "REVISION_SHA256",
  "context_digest": "REVIEW_CONTEXT_SHA256",
  "change": {"repository": "REPOSITORY_ID", "id": "change-1"},
  "change_version": 1,
  "policy_epoch": 0
}
```

Integration additionally binds an operation ID, protected target, expected target state, and the same exact subject fields. Against the intact local authority, retrying an identical operation ID returns its durable result; reusing it with different input is a conflict.

```json
{
  "operation_id": "operation-1",
  "target": "main",
  "expected_target": null,
  "revision": "REVISION_SHA256",
  "context_digest": "REVIEW_CONTEXT_SHA256",
  "approval_id": "approval-1",
  "change": {"repository": "REPOSITORY_ID", "id": "change-1"},
  "change_version": 1,
  "policy_epoch": 0
}
```

## Guided setup

`agentscm quickstart` (what `install.sh` and `npx agentscm` run) detects the repository, a Hub and supported coding agents, connects to AgentSCM Hosted Hub (`https://app.agentscm.ai`) by default when no checkout Hub, `AGENTSCM_HUB` or single saved Hub sign-in is present (or joins `--hub-url URL`, skips with `--hub skip`, or starts a local Hub with `--local` in `hub-server` builds), signs in and sets up your coding agents through `agentscm client setup` (token, hooks, MCP entry and skill). Every file it writes is announced first. Quickstart's own files are recorded in `~/.config/agentscm/quickstart.json` and each connected checkout in `connections.json`; `agentscm uninstall` removes exactly those, running `agentscm client remove` for each checkout. Details and limits: [setup guide](../setup-guide.md).

```sh
agentscm quickstart                     # interactive (defaults to https://app.agentscm.ai)
agentscm quickstart --yes --hub existing --hub-url https://hub.example.com \
  --agent-token-file ~/hub.token --agent claude
agentscm uninstall                      # asks first; --yes, --remove-hub-data
```

Flags: `--yes`, `--init` (also run `init-repo`; without it quickstart writes nothing to the repository), `--hub local|existing|skip|URL` (a URL is the same as `--hub-url URL`), `--hub-url URL` (default: bound checkout Hub, `AGENTSCM_HUB`, single saved Hub, or `https://app.agentscm.ai`), `--local` (same as `--hub local`, `hub-server` builds; thin-CLI builds hide local Hub flags and refuse them with guidance naming `agentscm login` and `https://app.agentscm.ai`), `--hosted` (print the self-hosted guide; connects only with `--hub-url`), `--hub-runtime native|docker` (`hub-server` builds), `--hub-port PORT`, `--hub-project NAME`, `--slack-config-file PATH` (see Slack), `--provider github|gitlab`, `--agent-token-file PATH` (skip sign-in and minting), `--github-login LOGIN` (required with `--yes --hub local` unless `gh` is signed in, `hub-server` builds), `--only` / `--agent claude|codex|cursor|copilot|gemini|droid|qwen|junie|crush|grok|antigravity|windsurf|cline|roo|opencode|amp|orca|t3code` (repeatable; default: every detected agent), `--no-agents`, `--no-modify-path` (do not add `~/.agentscm/bin` to your shell startup file, macOS/Linux), `--dry-run` (print every file and setting it would write, then stop), `--json` (one JSON object on stdout; progress on stderr). `--no-collisions` and `--tray` are accepted for older scripts and do nothing.

In the quickstart JSON report, `agents.installed` lists the agents set up for all projects. An explicitly requested agent appears in `agents.skipped` if its setup did not succeed. The separate `checkout.status` describes the checkout setup step in this run. It is `connected` when the step succeeds, `skipped` when quickstart continues after a checkout setup error (for example, a missing origin), and `not_attempted` when the step never runs.

### Client status

```sh
agentscm client status [--root PATH] [--check] [--json]
```

Without `--check`, status reads local configuration only. `--check` performs bounded authenticated
Hub reads and reports recent participation recorded by the existing native integrations. Missing or idle activity stays unknown. `--json` emits a versioned
status contract, including separate onboarding and local-activity binding identifiers.
`--capsule [summary|compact|clear]` (default `compact`) renders the checkout's local working-set handoff capsule in text and adds `capsule` to `--json` output.

A saved token is configuration, not proof of coordination. Each connection reports one
`connection` state in text and as `health` in `--json`, from the strongest evidence available:

| State | Meaning |
| --- | --- |
| `configured` | A token is saved and the Hub was not asked (no `--check`). |
| `no_usable_token` | The saved token file is missing, unreadable or not private. |
| `authenticated` | The Hub accepted the token during this check. |
| `renewal_pending` | Accepted, but inside the renewal window and not yet renewed. |
| `renewal_failed` | The last renewal was refused (the Hub's reason is included); coordination stops when the token ends. |
| `expired` | The token ended and nothing renewed it, whatever the Hub answers. |
| `revoked` | The Hub rejected a token that has not ended. |
| `unreachable` | The Hub did not answer, or gave an error or an unreadable answer; hooks fail open (except Copilot CLI command hooks on crash or non-zero exit), so coordination is unknown. |

`coverage` is separate: `verified` only when the Hub has seen both an agent's MCP and a native hook
for the checkout; `partial`, `unverified` and `unknown` otherwise. Whenever the Hub answered a check,
including with a refusal or an error status, `hub_build` (version and commit) is reported when the
Hub states one; it is absent when the Hub did not answer. `client doctor` prints the same state
and build, and stops with the reason, naming the build when known, when the Hub does not accept
the token.

## Shared actionable status

`agentscm work status` reads the Hub’s shared deterministic projection and prints states, named recipients, next actions, reservation visibility, an evidence revision and incomplete-coverage warnings. A reassessment row carries `reassessment_reason` when the Hub's merge facts explain why the Work is still open, as does an active row whose Work has some branches merged and others not; other rows omit it, and the `action` text states what happens next. Row evidence includes claim freshness, agent report kind/time and provider source coverage/check times; the overall read time is separate. `agentscm work status --json` prints the versioned response. It uses the configured repository credential and needs no generated briefing. `--work-id <id>` shows only that Work, in the same shape, including one the default list omits (finished Work, or unreserved Work whose branch merged); an ID this token cannot read is refused. `agentscm_work_status` takes the same `work_id`. Reports, provider observations and unknown activity remain separate; a merge or a quiet claim never proves task completion on its own (the Hub's own completion of merged Work is a recorded transition, not an inference).

## Usage telemetry

```sh
agentscm telemetry status
agentscm telemetry inspect
agentscm telemetry off
agentscm telemetry on
agentscm telemetry configure --endpoint https://example.com/v1/telemetry/batches --profile permitted-default
agentscm telemetry configure --profile consent-required
agentscm telemetry configure --profile unknown
agentscm telemetry configure --clear-endpoint
```

`status` reports `enabled`, `disabled` or `waiting` and a reason. `inspect` shows the bounded event fields without enabling transmission. `off` persists the opt-out and removes queued records and pseudonymous identifiers; `on` shows the disclosure and records an affirmative preference but still cannot send without an eligible profile and endpoint. `configure` only provisions the recipient and profile: it does not record notice or consent, and changing either binding clears collection state while preserving an explicit `off`. Configuration is per user. The endpoint must be an absolute HTTPS URL ending in `/v1/telemetry/batches`. `--endpoint` and `--clear-endpoint` cannot be combined; either may be combined with `--profile`. See [usage telemetry](../telemetry.md) for precedence, delivery and durability limits, data categories and activation limits.

## Demo

```sh
agentscm demo
```

`demo` simulates three agents against a throwaway local hub, using file names from the Git repository you are in, and prints the scripted results in the terminal. It never writes to the repository. Its last line names `agentscm quickstart` (or `npx agentscm`) for setup.

## Agent wiring

```sh
agentscm client status --check --json
agentscm client doctor
agentscm client service start
agentscm client service stop
agentscm client service status
agentscm client service auto-update <on|off>
agentscm client run
```

`service` controls the same native executable's macOS user resident. `stop` persists across login
and setup/update; only an explicit `start` enables it again. `status` separates invoked, installed
and running versions, lists running `client mcp` proxies older than the installed binary
(`stale_mcp_proxies`, or `null` when no installed binary exists or process inspection is
unavailable, such as on Windows), reports `auto_update` state (including `refreshed_version` and
`manual_attention` items from automatic and `agentscm update` user-scope integration refreshes on
macOS and Linux), and reports retained handoff recovery. `auto-update <on|off>` persists opt-out in
the client-service `auto-update.json` state file, governing both the 6-hour macOS resident checks
and the 24-hour detached background checks triggered by CLI and `client mcp` activity across macOS,
Linux, and Windows. The ordinary client
status adds bounded pending/stalled journal coverage. `status` also lists recent on-demand daemons
(`daemons`) and `pending_journal_items`. `run` alone is the explicit Unix foreground maintenance loop; it
runs no model, starts no agent and exposes no listener. Hooks start `run --on-demand <hub>` (hidden)
themselves: that daemon relays hooks over a same-user socket or pipe and exits when idle or
superseded. Linux managed startup
is not implemented; Windows retains next-call hooks/MCP behavior. Native hook waiters remain the
transport for notices, and receipt acknowledgement remains an operation of the actual recipient.
See [computer controls](../connect-this-computer.md) for setup/update, auto-update and cleanup limits.

```sh
agentscm init-repo [--agents claude,codex,cursor,copilot,gemini] [--hub-url URL] [--diff] [--yes] [--dry-run]
agentscm hook <claude|codex|cursor|copilot|gemini|generic> [--hub-url URL]   # called by agents, not by people
```

`init-repo` writes the committed agent instruction files for the chosen agents (all five by default) into the Git repository you are in: `AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `.cursor/rules/agentscm.mdc` and `.github/copilot-instructions.md`. It also offers an opt-in starting model policy, `.agentscm/model-policy.toml`, when there is none (also via `quickstart --init`, and interactively during `client setup`, `client connect`, and `quickstart` once an agent is set up), and always shows its contents before asking; an existing policy is never changed.

The starter routes Claude Code and Cursor exploration and documentation helpers without an explicit model to the economy tier, and can cap standard helpers without an explicit model to standard on frontier sessions. It keeps explicit choices for non-review helpers. Set `enforce_subagent_preferences = false` to turn off enforcement. If your `.gitignore` covers `.agentscm/`, add an exception to share the policy.

Code and security reviews require at least standard. On a known economy parent, the hook denies the dispatch and leaves the review pending approval. On a Sonnet parent the hook leaves a review without a model unchanged, raises an economy request to standard and caps an Opus request at Sonnet. The 0.20.1 release applies neither limit and leaves both requests unchanged. It skips the whole policy with a warning if the key is present, even when set to `false`. Leave the key out on mixed teams. Once all clients support it, set `allow_tier_upgrade = true` above `[roles]` to lift the cap while keeping the floor.

For `walkthrough map --review-packet` and `--delta-from`, the parent comes from `--parent-model`, then `AGENTSCM_PARENT_MODEL`, then the active session’s local audit if the session is unambiguous. If the known parent budget cannot cover the required tier, `recommended_model_tier` is null and `pending_approval_for_tier` names the minimum. Keep the review outstanding. After approval, use `--allow-tier-upgrade` or set `allow_tier_upgrade = true` in the repository policy to obtain a recommendation above budget. A full review still requires its original scope and tier. Unknown parents leave recommendations uncapped. Built-in `pr-gate` v1 uses these two packet modes directly for Round-1 and Round-2+ independent reviews without repository-local helper scripts. A packet alone never certifies that a review ran.

`init-repo` writes no MCP config, hooks or token. It needs no data directory and is idempotent. `--dry-run` lists what it would write (with `--diff`, the diffs) without asking, writing or needing a terminal, and wins over `--yes`. `--hub-url` (default: `AGENTSCM_HUB_URL`, then `hub.json`) fills in the setup command in those files and in the next steps it prints; without one they keep a `<HUB_URL>` placeholder. Each developer then runs `agentscm client setup --agent <agent> --hub <hub>` once per checkout; it prints one line per file it writes, and `--diff` prints each file's diff (AgentSCM's own part of a shared settings file) first. `--non-interactive` never waits for terminal input, for coding agents whose shell is a terminal: instruction files are only reported and a missing GitHub App install is an error, while sign-in may still open a browser or print a code. An agent with an MCP client but no native setup takes `--agent mcp`: the coordination skill and an MCP entry to paste, advice only ([any MCP agent](../agents.md#any-mcp-agent)). (`init` is the unrelated command that prepares a data directory.) `hook` takes the token from `AGENTSCM_HUB_TOKEN` or `AGENTSCM_HUB_TOKEN_FILE`, else `hub.json`; the hooks `client setup` writes instead pass `--client-connection` (also accepted for `gemini`), which uses only the checkout's saved connection and cannot be combined with `--hub-url` or `--repo`. Details, the file list and limits: [supported agents](../agents.md).

## Local Hub tokens

```sh
agentscm hub local-token --repo OWNER/NAME --login NAME [--name AGENT] [--hours 1..720]
```

Mints an agent token straight into the Hub database named by `AGENTSCM_DATABASE_URL`, for a Hub on
this computer with no forge connection and no forge sign-ins. The database must exist and match
this release; nothing is created or migrated. The token is printed once. See
agent tokens for a local Hub without a forge.

## Local Hub page

```sh
agentscm hub page --repo OWNER/NAME --login NAME [--bind 127.0.0.1:PORT]
```

Prints one link to the Hub's read-only local page, carrying a read-only token valid for 12 hours. It works on a local Hub without a forge connection or forge sign-ins, and the Hub must listen on a loopback address.

## Serving

```sh
agentscm --data-dir ./agentscm-data serve [--bind ADDR] [--max-concurrency N] [--collisions-repo PATH] [--timeline-workspace ROOT] [--browser-origin ORIGIN]... [--public]
agentscm --data-dir ./agentscm-data serve --explorer-repo ABS_PATH --explorer-repository ID [--explorer-spool ABS_PATH] [--browser-origin ORIGIN]...
```

`serve` serves collision warnings (`GET /v1/collisions`) for the trusted Git checkout named by `--collisions-repo`, and the experimental read-only native API for the data directory. `--bind` defaults to `127.0.0.1:7331`. A non-loopback `--bind` is refused unless `--public` is passed. The container image passes `--public` itself; publish the port on loopback only, or put authentication in front of it. `--timeline-workspace` serves one native workspace's timeline read-only under `/v1/local`. `--browser-origin` lets that exact origin read `/v1/local` cross-origin, and it requires `AGENTSCM_SERVE_READ_TOKEN`. See local template and timeline reads.

`--explorer-repo` and `--explorer-repository` enable the repository explorer
for one absolute Git checkout path and logical repository ID. It always requires
`AGENTSCM_SERVE_READ_TOKEN` and a loopback bind, including when `--public` is present.
`--explorer-spool` opts in to private capture from an existing absolute spool directory whose
namespace matches that ID. The explorer is Unix-only, reads immutable commits and performs no
fetch, checkout or execution.

## Trusted-local task workflow

`workflow start` is the integrated local entry for a task that will continue through checkpoint, inspection, checks, approval and landing. The command is hidden from general help because its schema remains experimental.

```sh
agentscm --data-dir ./agentscm-data workflow start \
  --change task-1 --workspace ./work --revision REVISION --issue task-1 \
  --intent "Update the example parser" \
  --criterion "The parser accepts the new form" \
  --scope crates/example \
  --path Cargo.toml --path Cargo.lock --path crates/example \
  --recipe RECIPE_SHA256 --toolchain TOOLCHAIN_SHA256 \
  --environment ENVIRONMENT_SHA256

agentscm --data-dir ./agentscm-data workspace expand ./work expand-1 0 \
  --path crates/shared
agentscm --data-dir ./agentscm-data workflow checkpoint checkpoint-1 1
```

Later steps: `workflow prepare OPERATION_ID` records the clean workspace tip as the source to land; `workflow inspect` prints the bounded diff and an `inspection` token; `workflow approve APPROVAL_ID --inspection TOKEN` approves that exact revision; `workflow integrate OPERATION_ID --inspection TOKEN` lands it. `TOKEN` is the `inspection` field of the `workflow inspect` JSON.

Repeated `--path` values select the ordinary files materialized into the workspace. They are independent from repeated `--scope` values, which declare the review-context boundary. Expansion advances only the workspace generation; `workflow checkpoint` at that new generation advances the workspace base and updates the guided Change context. Omit `--path` for a full workspace, or use a sole `--path .` as an explicit full-tree selection. See task-scoped source and workspaces for the full flow and boundaries.

## Skill workflows

`skill-workflow` is the experimental local runner for a graph of checks on one immutable native
revision. It is separate from the hidden guided `workflow` command mentioned above. Prepare an
existing native data directory, a packaged `SKILL.md` and a strict JSON definition as described in
skill workflows.

```sh
agentscm --data-dir ./agentscm-data skill-workflow plan workflow.json
agentscm --data-dir ./agentscm-data skill-workflow run local-run-1 workflow.json
agentscm --data-dir ./agentscm-data skill-workflow status local-run-1
agentscm --data-dir ./agentscm-data skill-workflow resume local-run-1 --max-steps 1
agentscm --data-dir ./agentscm-data skill-workflow cancel local-run-1
```

Those commands work as shown for source-only workflows. Command steps require a current Change
and `command/v1` review context plus paired `--docker` and `--docker-socket` flags on `run` and
`resume`. Cancelling a running command needs the backend flags too. Use
`skill-workflow recover RUN_ID STEP_ID --docker PATH --docker-socket SOCKET` to reconcile an
interrupted command without replaying it. See the guide for recipe binding and cleanup limits.

Execution and recovery are local CLI operations. The native API and operator-mapped hub/MCP
inspect retained runs. The optional Claude Code loop
adds `skill-workflow configure`, `check`, `claude-stop` and `require`. Configured native targets
require an exact-current finalized graph receipt; a standalone successful run is not an approval.

The reusable workflow library loads one strict, named and
versioned manifest at an explicit native path. `inspect` is read-only, `configure` binds the
template to the existing Change and installs the first immutable target requirement, and
`handoff` reads a retained run without advancing it:

```sh
agentscm --data-dir ./agentscm-data skill-workflow library inspect CHANGE \
  --library skills/checks/v1/workflow.json
agentscm --data-dir ./agentscm-data skill-workflow library configure CHANGE \
  --library skills/checks/v1/workflow.json
agentscm --data-dir ./agentscm-data skill-workflow handoff RUN_ID
agentscm --data-dir /absolute/native-data skill-workflow mcp \
  [--allow-configure] [--allow-execution] \
  [--workspace /absolute/native-workspace] \
  [--docker /absolute/docker --docker-socket /absolute/docker.sock] \
  [--claude /absolute/claude]
```

Manifest and package bytes come from the Change's exact native revision. Review the inspected
graph, skill, resources and recipes before configuring it. Separate manifest files are recommended
for separate versions; there is no mutable tag or update command. Explicit configuration refreshes
a valid stale policy epoch. It rejects a stale target base, an existing target requirement and a
source-only graph paired with command requirements before changing the Change. Inspect a stale base
with `show REPOSITORY CHANGE`, `policy` and `target TARGET`, then publish a reviewed next context
with `context EXPECTED_VERSION FILE`; these state checks do not establish source or rebase
correctness. An interruption during the later multi-transaction installation can leave partial
retained state and is reported for inspection. Source-only `check` needs no execution flags;
command and Claude-review steps require their respective operator-selected backends.

Handoff preserves failed, unknown and omitted results and never executes, approves or lands source.
It reports only bindings retained by the definition: command actions carry a historical
Change/context binding that may no longer be current, while a source-only handoff carries source
and run identity without inventing Change attribution. The configured `check` output carries its
current context and receipt.

`skill-workflow mcp` is a local Unix stdio server for any MCP-capable client. Read-only startup
advertises library inspect and workflow handoff. The two explicit allow flags separately advertise
library configure and check. The operator fixes the native data directory, workspace and execution
backends in the server command; requests cannot override them. This is distinct from the remote Hub
MCP, which exposes retained workflow status only. Client identity does not choose the reviewer: a
`claude_code_review` step still requires the fixed `--claude` backend, whichever MCP client made the
call. No native Grok workflow integration or live-client qualification is implied.

Further `skill-workflow` commands support the Stop triggers. `claude-stop` and `codex-stop` take the arguments of `check` plus the Stop-only `--review-only` flag (rejected by `check`), emit at most one automatic repair block per unique terminal `run_id` before settling unqualified with the root failure summary, and settle setup/store errors, cancelled runs, and `--review-only` runs without spending repair turns. `remote-codex-stop` takes the arguments of `remote-check` and `remote-stop` for hosted workspaces. `task-stop` and `task-codex-stop CHANGE --endpoint URL --repository OWNER/NAME --profile ID --token-file ABS_PATH --workspace PATH` are read-only Stop hooks for agent-owned tasks: they pass only when the facade `qualification` is current and qualified and the clean workspace base is the qualified revision, and never run, upload, finalize or checkpoint (see agent workflow tasks). `install-stop --settings FILE [--apply] [--remove [--workspace PATH]] -- <claude-stop|remote-stop|codex-stop|remote-codex-stop|task-stop|task-codex-stop> ARGS...` previews by default and writes the hook entry into an operator-local Claude Code or Codex hook file only with `--apply`; it replaces only the same workspace's entry, whatever the stop subcommand or change, and `--remove` removes all its entries or only those for `--workspace`. The Stop handlers require `stop_hook_active` and allow at most 8 consecutive automatic continuations per agent, session, workspace and change; a parse error in a Stop subcommand exits 1, a non-blocking error. See the Stop hook guide and the hosted variant.

## Portable responsibility and operating policy

`continuation` and `operating-policy` are experimental Unix commands for one trusted local
operator. They use the existing Hub Work API and local workflow infrastructure. Run each
command with `--help` for its full arguments.

`continuation` enrolls managed Work and previews a bounded disclosure to installed Claude Code
or Codex. Explicit confirmation launches the selected client; validated results can replace one
approved source file and retain an artifact. Subsequent runs preserve the Work identity, context
and useful results. Arbitrary externally running native sessions cannot be taken over. See
portable responsibility for enrollment, confirmation,
recovery and the managed-effects boundary.

`operating-policy` drafts typed contracts from plain-language rules, retains owner review and
rehearsal, and explicitly activates a version against an installed pipeline rule. Provider-confirmed
post-merge events reserve bounded artifact workflows; the operator runs the retained dispatch.
Pause and revoke prevent subsequent managed effects and preserve history. See
operating policy for inspection, activation, dispatch and recovery.

`operating-policy recover` accepts paired `--reconcile-operation OPERATION_ID` and `--observed-seq N` for explicit owner reconciliation of a retained ambiguous administrative request. It preserves that request with an unknown outcome; see the operating-policy recovery guide. `operating-policy rebind DISPATCH_ID --expected-generation N --work-generation M` points the dispatch's Work binding at the Work's current generation after a release and resume, or a reopen, by the dispatch's own session; it previews unless `--apply`.

Neither command grants forge merge permission or controls unrestricted tools in unrelated agents.

## Agent-owned workflow tasks

`agent-task` is the Unix operator/client route for the same authenticated task facade and existing workflow journal described in agent-owned workflow tasks. It does not create another scheduler and does not invoke the server executor.

Generate an owner-private signing key, then use the reported public identifiers when preparing the strict enrollment JSON. The CLI never accepts private key bytes in arguments and never overwrites an existing key file.

```sh
agentscm agent-task key-generate /secure/collector.key
agentscm agent-task key-info /secure/collector.key
agentscm agent-task command-runtime-info --docker /usr/local/bin/docker \
  --docker-socket /var/run/docker.sock --state-dir /secure/collector-state
agentscm agent-task review-transport-info --claude /usr/local/bin/claude \
  --state-dir /secure/collector-state
agentscm --data-dir /srv/native agent-task enroll enrollment.json --private-key /secure/collector.key
agentscm --data-dir /srv/native agent-task profile-install collector-profile.json
agentscm --data-dir /srv/native agent-task inspect REGISTRATION_ID --profile PROFILE_ID
agentscm --data-dir /srv/native agent-task revoke revocation.json
```

Enrollment JSON is the version-1 `ExecutorEnrollment` object. `key-info` supplies `verification_key_id`, `verification_key_sha256` and `public_key_hex`; set a positive immutable `registration_epoch`, repository, executor/operator IDs, allowed step IDs, `signature_algorithm: "ed25519"` and `issued_at_ms`. Revocation JSON is the version-1 `ExecutorRevocation`; `revoked_at_policy_epoch` must equal the currently reported policy epoch plus one. A profile is the strict version-1 `CollectorProfile` described in the task contract and is immutable after installation. The two transport-info commands supply the otherwise internal runtime/executable/provider digests for its action. The review probe checks the selected executable and existing Claude Code subscription authentication but performs no review/model call.

```json
{
  "version": 1,
  "registration_id": "laptop-tests-1",
  "executor_id": "laptop-tests",
  "operator_id": "workspace-operator",
  "repository": "NATIVE_REPOSITORY_ID",
  "step_ids": ["test"],
  "registration_epoch": 1,
  "verification_key_id": "KEY_INFO_VALUE",
  "verification_key_sha256": "KEY_INFO_VALUE",
  "signature_algorithm": "ed25519",
  "issued_at_ms": 1792368000000
}
```

Every task operation is a strict tagged `AgentTaskRequest` JSON file sent to the shared authenticated HTTP facade. This covers `requirements`, `next`, `instructions`, `reference`, `claim`, `collector_claim`, `heartbeat`, `result`, `status`, `cancel`, `reconcile`, `recovery`, `collector_descriptor` and `collector_finalize`. The server supplies the actor from the bearer token; the JSON cannot select credentials, native paths, executables or providers.

```sh
agentscm agent-task call --endpoint https://hub.example.com --repository acme/widgets \
  --profile laptop-checks --token-file /secure/agent.token request.json
agentscm agent-task upload --endpoint https://hub.example.com --repository acme/widgets \
  --profile laptop-checks --token-file /secure/agent.token upload.json
```

For example, a requirements request contains only the exact workspace subject; subsequent responses supply task IDs/digests used by claim and status requests.

```json
{
  "operation": "requirements",
  "subject": {
    "change_id": "change-1",
    "change_version": 3,
    "context_digest": "CONTEXT_SHA256",
    "revision": "REVISION_SHA256",
    "requirement_digest": "REQUIREMENT_SHA256"
  }
}
```

For trusted collection, save the exact `collector_descriptor` result and use the same locally available authoritative native data directory. A command profile requires the pinned Docker executable and local socket; a review profile requires the pinned Claude Code executable. The profile, not the client, selects recipe, image, model, limits and provider scope.

```sh
agentscm --data-dir /srv/native agent-task collect \
  --endpoint http://127.0.0.1:7331 --repository acme/widgets --profile laptop-checks \
  --token-file /secure/agent.token --descriptor descriptor.json \
  --state-dir /secure/collector-state --private-key /secure/collector.key \
  --transfer-request-id upload-001 --docker /usr/local/bin/docker \
  --docker-socket /var/run/docker.sock
```

Collection rechecks current authenticated authorization before external dispatch and before signing/upload. The signed transfer is durably retained first. If upload fails, do not run `collect` again: retry the exact bytes with `retry-upload` and the identical descriptor, state directory, key and transfer request ID. Uncertain reserved effects remain nonpassing and cannot be rerun through this recovery path.

Task-only profiles do not download native source or authority state. The collector must already have the exact immutable revision, context and installed requirement in `--data-dir`; automatic independent-laptop bootstrap and two-machine collector portability are not implemented. Token/key/state paths must be absolute, outside candidate source and located directly in an owner-private directory; the CLI opens the verified immediate parent and leaf without following a final symlink. Trusted ancestors may include platform aliases such as macOS `/var`, and the whole operator account remains trusted. Loopback IP HTTP is allowed for a local hub; other endpoints require HTTPS. Requests use no proxy, no redirects, finite timeouts and bounded input/output.

## Local validation and local CI devices

Org-managed `local-validation` attestation, Hub validation summaries, reconciliation and `local-ci device` enrollment live in [AgentSCM Hosted](https://agentscm.ai/hosted/).

## Local workspaces and offline exchange

Keep the initialized repository data directory outside the working directory. Start a Change for `REVISION` before creating its workspace. Workspace checkpoints advance the local workspace base; updating the Change's review context remains an explicit operation.

```sh
agentscm --data-dir ./agentscm-data workspace create ./work CHANGE_ID REVISION
agentscm --data-dir ./agentscm-data workspace create ./work CHANGE_ID REVISION --path src --path Cargo.toml
agentscm --data-dir ./agentscm-data workspace expand ./work EXPAND_OPERATION EXPECTED_GENERATION --path tests
agentscm --data-dir ./agentscm-data workspace path-state ./work path/to/file
agentscm --data-dir ./agentscm-data workspace status ./work
agentscm --data-dir ./agentscm-data workspace preview ./work --limit 1000
agentscm --data-dir ./agentscm-data workspace checkpoint ./work OPERATION_ID 0
agentscm --data-dir ./agentscm-data workspace state ./work

# Sender creates an offer; receiver requests its missing objects.
agentscm --data-dir ./agentscm-data sync offer offer.json REVISION
agentscm --data-dir ./receiver-data init
agentscm --data-dir ./receiver-data sync request offer.json request.json
agentscm --data-dir ./agentscm-data sync bundle offer.json request.json source.bundle
agentscm --data-dir ./receiver-data sync import source.bundle ./transfer-state
```

Offer, request and bundle output paths must be new. Imports preserve source identities and validate complete source/history closure. They do not import approvals, protected targets, policy or review contexts. Transfer state and workspaces can contain private source; keep them outside the product checkout and back them up or remove them according to your own retention needs.

`workspace preview` lists the files a checkpoint would capture and the paths that `.gitignore`, `.agentscmignore`, the private `.agentscm-workspace/exclude` or (with a root `.git`) Git's own exclude files leave out, each with its deciding rule; it never prints contents. Base paths are always captured within the effective scope; out-of-scope base paths remain inherited unchanged. See source selection.

Without `--path`, `workspace create` retains full-workspace behavior. Repeated `--path` values select exact base paths and descendants; `--path .` selects the full tree. Each scope construction accepts at most 256 roots and 65,536 total path bytes before canonicalization. `workspace expand` durably adds roots under an operation ID and expected workspace generation. It preserves dirty paths already in scope but refuses newly selected local occupants; move an out-of-scope occupant aside, expand, then reapply its edit. `path-state` distinguishes `materialized`, `missing_local`, `unmaterialized`, `outside_scope_local` and `nonexistent`. Scoped checkpoint overlays only materialized scope on the complete base: a missing tracked in-scope path is deleted, while an unmaterialized base path is preserved. See task-scoped workspaces.

Durable trusted-local native merge sessions retain divergent
conflicts, bounded same-file text merges and generation-checked workspace
application. See workspaces and offline exchange.

## Git snapshot bridge

Capture one explicit, clean Git commit as a single native root revision. This is a one-way snapshot, not Git history import, and it never writes to the Git repository. The receipt path must be new, or byte-identical from an earlier run of the same capture, and outside the checkout, its Git directory and the data directory.

```sh
agentscm --data-dir ./agentscm-data git-snapshot preflight --repository ./checkout --revision COMMIT
agentscm --data-dir ./agentscm-data git-snapshot capture --repository ./checkout --revision COMMIT --receipt ./receipts/snapshot.json
```

`capture` writes `progress: ` lines to standard error when it is a terminal or when `--progress` is given (at most one line per file read chunk and per batch, plus one when the revision is published); standard output stays one JSON value, and on failure the error JSON is the last line of standard error. `preflight` is read-only and never opens the data directory. Unsupported entries (gitlinks, symlinks whose target is not an in-tree relative path, non-portable paths and others), uncommitted tracked changes (including edits hidden by skip-worktree or assume-unchanged) and configured Git filters make a tree ineligible; no partial snapshot is written. See the Git snapshot guide for the profile, receipt, Git invocation and limits.

## Supported skills (experimental)

`agentscm skill` browses the first-party skills embedded in the binary, and any repository skills the lock pins, and adopts them per repository. Adoption is the lock file `agentscm-skills.lock.json` at the repository root; committing it is the review. Evidence an agent records is **self-reported**: the Hub stores what the session said, and every gate satisfied that way is labelled `[self-reported]` in `status` output. On a GitHub connection the Hub also records green checks, an approval and the merge it reads from the forge; a gate satisfied only by those is labelled `[observed]`. After an observed merge, `status` names any gate the merge went past.

- `skill list [--json]` and `skill show NAME [--version N] [--json]` work offline: summary, when to follow it, prerequisites, what it is not for, parameters with defaults, gates (id, who, enforcement, minimum assurance), an adopted marker from the lock file and, for `show`, the agent procedure (`SKILL.md`) under "Procedure:". The `sha256` is a bundle digest of `skill.json` and `SKILL.md`.
- `skill add NAME [--version N] [--param key=value ...]` pins the embedded manifest (sha256, source `first_party`), validates parameters against it (`key=null` resets one) and prints a before/after of the pin. `skill add NAME --path PATH [--param ...]` pins a skill defined in this repository instead: `PATH` is its `skill.json` (manifest and procedure regular files of at most 64 KiB each, not symlinks), the pin's source is `repo_local` and its sha256 covers the manifest and the procedure, so editing either needs a new pin. A built-in skill's name is refused. Repository skills need a forge connection (GitHub): the Hub reads them from the default branch. `skill list` and `skill show` include repository skills the lock pins; `skill show` prints the procedure only while this checkout's files match the pin. `skill remove NAME` removes it. Neither commits.
- `skill report-adoption` sends the lock file to the Hub (`PUT /v1/hub/repos/{repo}/skills/adoption`) and prints which adoption source the Hub applies. When the repository has a forge connection the Hub refuses the report (409 `forge_authoritative`): the lock file on the default branch is the only adoption, so merge it there. A lock that pins a repository skill is refused too (400, repository skills need a forge connection), and the command exits non-zero.
- `skill status [--branch B] [--json]` shows the branch's run: gates, state, the next action and whether finishing is blocked. Plain-text output also prints a `Stop hook:` local-release line when a `skill-cap` or `--release` marker is active for the branch's local `HEAD` (`--json` omits it so the `RunView` schema is unchanged).
- `skill evidence --gate G --kind K --summary S [--url U] [--pr N] [--skill NAME] [--detail-json FILE] [--branch B]` records self-reported evidence at `git rev-parse HEAD`. The Hub refuses a review recorded with the same agent token and session as an author, and evidence for a commit older than the run head. A refusal (for example `stale_head`, `not_independent`) is printed with its message and exits non-zero.
- `skill stop --agent claude|codex|cursor` is the workflow Stop hook that `agentscm client setup` and the Claude Code and Codex plugins install (and Cursor can invoke with `--agent cursor`); the stale-base auto-merge and conflict gate runs by default on feature branches unless `.agentscm/no-stale-base-gate` exists (supporting Git 2.43+ on non-partial clones and requiring Git 2.45+ for `--no-lazy-fetch` on partial clones; healthy checks stay silent while `Unknown` or unsupported capability states emit a non-blocking warning on standard error), while skill-gate checks only run when a lock file pins them. `skill stop` also rehearses stale but textually clean branches in a temporary worktree, blocking on check failure, `0` tests executed, or an in-flight background rehearsal (up to `60 s` under `<data_dir>`, capping repeated timeouts to fail-open `Unknown`), and credits `prevented_integration_failures` locally when a blocked failure is fixed on a later head. It reads the hook JSON on standard input and blocks (`{"decision":"block","reason":...}` for Claude/Codex; `{"followup_message":...}` for Cursor, or `{}` on allow/cap) while the branch's run needs the agent (`blocks_finish`), or when `pr-gate` is adopted, the branch is not the default branch, has commits ahead of it and has no run yet. It applies to every adopted skill, built in or repository-defined, that has a Stop-enforced gate; a branch's run of any other skill never blocks. A reviewer that records its `independent_review` under its native session ID (`--session`, or `session` on the MCP tool `agentscm_skill_evidence`) is not held at a gate the author must do; the author's session still is. The stale-head check applies to `pr-gate` only. It also blocks, at any gate before the merge, when local `git rev-parse HEAD` differs from the head the run last saw (record tests for the new commit; the review must be redone). It allows the stop with a note when the lock pins `pr-gate` but the Hub has not adopted it yet. It never blocks while waiting on CI, approval or merge, stops blocking after 4 consecutive continuations in a turn (5-minute warm-cache TTL) — persisting that local release for the session on the current `HEAD` across subsequent turns until a new commit moves `HEAD`, and posting a best-effort `blocker` checkpoint (10 second budget) on the stopping session's lead branch Work (setting Work to `blocked`, cleared via `resolve_blocker` on `agentscm_work_checkpoint`) — (each Stop check has a 40 second budget, and the installed hook has a 45 second timeout), and allows the stop with a warning on standard error when there is no connection, the Hub is unreachable or the directory is not a Git repository (a missing lock file skips only the skill-gate check).

Status, evidence, report-adoption and stop use the checkout's `agentscm client connect` connection. The installed hook runs `agentscm --no-telemetry --data-dir <config dir>/agentscm/skill-stop skill stop --agent claude|codex|cursor`, with an absolute per-user folder so its attempt counter is never written inside a repository. Rerun `agentscm client setup` to add it to an existing install. `skill-workflow install-stop` only installs its own Stop subcommands, and a hand-added `skill stop` entry is reported as a duplicate AgentSCM hook. Without the hook the gates are still recorded and shown but nothing blocks.

The one fetch that `skill stop` makes uses your own Git settings, credential helpers and SSH agent, without prompts or repository hooks; when it fails the check does not block, `agentscm client doctor` shows it until a later check can fetch, and refused credentials are reported in one session (not in Cursor), then not again until a check has fetched.

The `skill stop` rehearsal runs pytest, unittest, Cargo or the `package.json` test script (npm, pnpm, yarn or bun). For `package.json` it links the checkout's installed packages into the temporary tree and never installs any; workspaces, a changed lockfile, missing packages, or a script that also fails without the merge are inconclusive and do not block. Each side of the merge is tested alone to tell: a side whose own check is pytest, unittest or Cargo, or whose packages do not fit, is not compared, and if the other side passes, the stop is blocked even when the failure is that side's own.

## Limits

- Paths use portable ASCII, at most 1,024 bytes per path and 255 bytes per component. A checkpoint accepts at most 4,096 changed paths and 16,384 directory prefixes summed across those paths. This aggregate work limit is checked before publishing objects; it is not a latency guarantee.
- The local SQLite profile trusts its operator and filesystem. The optional `agentscm team` profile adds scoped identity and explicit roles but requires a trusted local PostgreSQL/filesystem and separately configured HTTPS proxy; it provides no hostile-code sandbox.
- `initialize-target` and `prepare-landing` re-qualify the full reachable history of the head or landing revision on every call, so cost grows with history. Qualification fails with a limit error beyond 100,000 reachable objects or 1,000,000 qualification visits, and `prepare-landing` walks at most 100,000 first-parent steps. This is a current limit; incremental qualification from an admitted target is not implemented.
- SQLite is one local writable authority. Starting more containers does not scale or safely replicate it.
- Exact-source command checks, bounded Claude Code review, enrolled signed collector transfer and an opt-in hosted source-transfer profile exist under their documented trust and runtime limits. They do not provide general multi-machine workspace synchronization or automatic failover. Git history import, continuous Git synchronization, service quotas, native retention leases and garbage collection remain incomplete. The Git snapshot bridge captures only one committed tree, without history. Executable files and in-tree symlinks are captured as entry kinds under profile `agentscm-git-snapshot/v2`; other permission bits are not preserved.
- Objects remain until the operator removes the data directory. Operators must back up the data directory consistently and provide their own recovery procedure.
- Service bounds are default limits, not measured capacity claims or service-level objectives.

The authority upgrades schema v1 through v8 to v9 transactionally on open. The v1 migration retains historical events and exact completed-operation retries, labels their semantics as legacy, and revokes unconsumed opaque approvals. The v3 schema adds controller check attempts and evidence. The v4 schema adds the integration event kind and the landing preparation journal. The v5 schema adds isolated `command/v1` check attempts and records. The v6 schema adds command check cleanup custody. The v7 schema adds immutable target workflow requirements and exact-subject receipts. The v8 schema adds workflow executor enrollments. The v9 schema adds collector profiles. Legacy context hashes never become retained review evidence. Older binaries reject newer schemas; there is no downgrade path. Use an independently verified consistent backup before upgrading valuable data. The trusted-local recovery command requires physical quiescence, old-writer isolation and explicit external-state reconciliation; it does not provide automatic failover.

## Dependency notices

`agentscm work dependency-notices --session SESSION --after 0 --limit 20` reads the latest recorded and freshly evaluated prerequisite state for both current leads. Continue with `--after NEXT_AFTER --through THROUGH`. Reads acknowledge nothing. The ordinary CLI `work preflight` and `work start` opt into dependency state; unknown legacy conditions remain unknown after a Work report finishes.

The CLI automatically requests bounded holder intent on start/preflight, coordination inbox and transition conflict paths. `agentscm work status --json` includes `waiting_on` owner actions from existing structured dependency notices; repeated reads do not duplicate a notice, and releasing files or reporting finish does not satisfy an unverified prerequisite.
