---
title: "Local validation attestations"
---

# Local validation attestations

For the explicit opt-in Hub archive and one-summary mode, see [Hub local-validation summaries](hub-local-validation.md). This guide and existing `attest-pr.sh` wrappers describe standalone publication; enabling a Hub does not switch those writers automatically.

> **Experimental.** Unix only, GitHub only, trusted-local. One maintainer key is enrolled. The verifier workflow was qualified before merge by running it under `act` against live GitHub on pull request #86: a signed failure (`failure` on that head), then a fix and a signed pass (`success` on the new head). Tampered, wrong-repository and other-head attestations were checked with `local-validation verify` against the same live comment bodies and gave `pending`. That workflow has since been replaced by `agentscm local-validation reconcile`, whose adversarial cases are tested against a fake GitHub and real local bare Git transports; the authenticated GitHub command boundary is inspected with a test-only local transport reroute. Individual live public-PR observations do not qualify private acquisition or every event and recovery route. Contributors without an enrolled key or local PostgreSQL and S3 need neither: the hosted pull request checks and `Merge batch gate` gate a merge.

A maintainer can run the repository's gate on their own machine and attach a signed, Git-bound record of the result to a pull request. A separate verifier workflow checks that record and publishes the `agentscm/local-validation` commit status. This attestation is optional evidence; do not run it for every pull request. It is worth running on a release candidate, or for a change to code that behaves differently on macOS, because hosted CI never runs the tests on macOS (its macOS release-target builds run nightly and on dispatch, build and Clippy only). See [Hosted CI and required checks](#hosted-ci-and-required-checks).

## What exists

- `agentscm local-validation run|show|post|verify|reconcile`: see the [CLI reference](../reference/cli.md#local-validation-attestations). `run` refuses a dirty tree, runs `.github/local-validation/recipe.json` with an allowlisted environment (see the trust boundary), retains each command's output as `<sha>.cmd<N>.stdout|stderr` in the state directory, and signs a portable-evidence-v1 envelope plus a `record` artifact bound to the repository, commit, tree, base ref and merge-base. Failed runs are signed too.
- Repository configuration in `.github/local-validation/`: `recipe.json` (the path-selected Rust gate, skipped only when every changed path is in the excluded design and Markdown documentation set, plus path-selected routine checks, both described in [contributor testing](../contributor-testing.md#routine-local-checks)), `policy.json` (repository ID, recipe digest, required PostgreSQL and S3 services, 30-day maximum age, epoch) and `registry.json` (issuer keys). A test fails when `policy.json` drifts from `recipe.json`.
- Optional recipe fields for non-Rust repositories: `dependency_files` (relative paths, 1 to 16, no duplicates, only letters, digits and `-_.:/`; each is digested at the commit and bound into the signed evidence as a dependency, and a missing file fails `run` before any command runs) and `toolchain_probes` (argv lists, 1 to 15, each recorded as its first output line or `<argv>: unavailable`). When absent they default to `Cargo.lock`, `rust-toolchain.toml` and `rustc -V`, `cargo -V`, `cargo nextest --version`; `git --version` is always appended. Declaring either field changes the recipe digest, so the policy must pin the new digest.
- Optional recipe command field `paths`: a list of 1 to 64 Git pathspecs, evaluated relative to `--repo` against `git diff-tree -r --no-renames` between the merge-base and the head. A command is required only when the change touches a matching path; absent means always required, and an empty list is rejected. Matching is Git's default wildcard matching, so `*` also matches `/` and `*.md` matches Markdown at any depth. The only long magic allowed is `:(glob|literal|exclude|top)`; short magic, `attr` and `icase` are rejected. Declaring `paths` changes the recipe digest, so the policy must pin the new digest. `run` runs only the required commands, in recipe order, and records the rest in the record's `not_required`; the coverage list reports them as `not required: <id>`, separate from `skipped: <id>` (commands not run after a failure). `verify` and `reconcile` recompute the required set from Git and fail unless every required command ran in order and `not_required` equals the remaining recipe ids exactly, so a forged "not required" claim fails.
- Trust inputs: `--config-dir` (default `.github/local-validation`) and `--verifier-workflow` (default `.github/workflows/local-validation.yml`), `--config-dir` relative to `--repo` and `--verifier-workflow` relative to the repository root, on `run`, `verify` and `reconcile`. A change to either requires every command regardless of `paths` and is never exempt. This is built in and not configurable in the policy.
- Optional policy field `exempt_paths`: a list of 1 to 64 Git pathspecs with the same syntax and limits as `paths`. Absent means nothing is exempt. Declaring it changes the policy digest. See `reconcile` below.
- `agentscm local-validation reconcile` is the verifier. It reads `policy.json`, `recipe.json` and `registry.json` from `--config-dir` (default `.github/local-validation`, relative to the default-branch checkout `--repo`, no `..`), and the API token from the environment variable named by `--token-env` (default `GH_TOKEN`). It lists every open pull request whose base is `--base`; one with a marked comment from `OWNER`, `MEMBER` or `COLLABORATOR`, a marked comment whose enrolled signature authenticates this repository/head/base under the current policy, or an existing `agentscm/local-validation` status on its head is opted in, and the rest are left alone, except for the exempt-path check below. It sets `pending` on every opted-in head first, so a crash can leave `pending` but not a stale `success`. It then fetches each head from the direct `remote.origin.url` as Git data, verifies the signed comments and, immediately before each write, re-reads the open pull requests and the same eligible comments (id and update time); if the head, base or comments changed it writes nothing and a newer event owns the verdict. It posts `success`, `failure`, `error` or `pending` on exactly the verified head SHA. If a head cannot be fetched (for example an unreachable origin, insufficient opt-in credentials or a lagging `refs/pull/N/head`), nothing more is written for it, it stays `pending`, the PR and head are logged and the run exits 1. A head shared by several open pull requests gets `pending` with a reason saying it is unsupported. A deleted attestation comment, or an edit that removes the marker, leaves no applicable attestation and so replaces the old verdict with `pending`. An incomplete listing of pull requests, comments or statuses fails closed: nothing is written for that read. It exits 0 when every pull request was handled or left pending for a newer run, 1 on any error, unread input or auth or rate-limit stop, and 2 when the policy's repository is not `--github-repo`, authenticated fetch uses a nonproduction API or noncanonical origin, the origin transport is unsafe, `--config-dir` or `--verifier-workflow` is unsafe, or `--config-dir` is unreadable at `HEAD` or dirty (nothing written).
- Every anonymous or authenticated reconciliation fetch runs through one per-run private bare Git directory with an empty template and empty private home. System, global, include and checkout transport configuration are excluded; credential helpers, prompts, redirects, hooks, fsmonitor, submodules, maintenance, lazy fetching and executable transports are disabled. The explicit validated origin URL is used for the base, pull ref and final default-branch configuration freshness fetch, with objects written to the checkout's resolved object directory. After a base fetch succeeds, a separate bounded credential-free command updates the checkout's `origin/<base>` ref. Pull code is never checked out or executed.
- Anonymous fetch is the default. It passes no API token to Git and accepts credential-free HTTP(S), `file` and local-path origins; userinfo, SSH, Git and external-command transports are refused. `--github-authenticated-fetch` is an explicit private-repository opt-in and works only with the exact API URL `https://api.github.com`, a policy repository matching `github.com/OWNER/NAME`, and one direct origin exactly `https://github.com/OWNER/NAME` with an optional `.git` suffix. It reuses the selected API token as an `Authorization: Basic base64(x-access-token:TOKEN)` extra header only in each fetch child's runtime Git environment, scoped to the canonical repository URL. The token and encoded header are absent from argv, persistent Git configuration and surfaced transport diagnostics.
- When the policy sets `exempt_paths`, `reconcile` also checks every open pull request on `--base`, opted in or not, against Git: one fetch per pull request, so cost grows with the number of open pull requests. If the change from the merge-base to the head is non-empty, touches no trust input and every changed path matches an exempt pathspec, it posts `success` with the description `not required: only exempt paths changed`, with no attestation, no opt-in and no `max_age_seconds`. This wins over any attestation verdict for that head. An empty diff, a mixed change or a head that cannot be read is never exempt, and a head shared by several open pull requests is not exempted. Other unmarked heads still get no status. If an unmarked head cannot be fetched or read, nothing is written for it and a warning is logged; it does not affect the exit code, because an unmarked head has not opted in. An opted-in head that cannot be fetched still exits 1.
- `.github/workflows/local-validation.yml` is a thin caller of the reusable `.github/workflows/local-validation-reconcile.yml`, pinned to an exact published release and full commit SHA, which installs that provenance-checked binary and runs `reconcile`. The verifier does not pick up a change to its own code until the pin moves. It runs on `pull_request_target` (opened, synchronize, reopened, and edited only when the base branch changed) so that a head that changes only exempt paths gets its status promptly, on a PR comment that starts with the attestation marker from an `OWNER`, `MEMBER` or `COLLABORATOR` (created, edited or deleted; an edit that removes the marker also runs it; other commenters are ignored and the signature still decides), on pushes to `main` that touch `.github/local-validation/**` or the workflow itself, and daily. There is no manual dispatch. All runs that pass the trust filter share one repository-wide job-level concurrency group (`local-validation`, queued rather than cancelled; job-level so that ignored comments never enter it and cannot cancel the queued run) and every run reconciles all open pull requests on the default branch. Runs are full sweeps because GitHub keeps only the newest queued run per concurrency group, so a per-PR run could be superseded by another PR's run and leave a stale `success`. Its first step, `Invalidate stale successes`, runs before checkout, toolchain and build and uses only `gh` to set to `pending` every `success` among the `agentscm/local-validation` context and any `agentscm/local-validation/<check>[/<constituent>]` contexts (see [multiple checks](#multiple-checks-experimental-unqualified)) on every open default-branch pull request head, each written with its own context name, so a setup failure cannot leave a stale `success`. It reads every page of each head's status. A head whose status read fails is treated as unknown and its legacy context is set to `pending` anyway. A failed or unexpected write for one head is reported with `::error::` and the SHA, the step continues with the next head and still exits 0 so that setup and `reconcile` run (reconcile retries and reports its own errors). It leaves contexts that are absent (not opted in), `pending`, `failure` and `error` alone. A listing failure or an invalid head SHA fails the step before any status is written. The 5-minute step timeout can also stop it partway, leaving later heads unchanged and skipping `reconcile`. It never checks out, builds or runs PR code.
- Status count: every run (each trusted attestation comment event, each pull request opened, synchronize, reopened or retarget event from any author, each push touching verifier inputs, and the daily run) writes two statuses (`pending`, then the verdict) on every opted-in head, plus one earlier `pending` from the invalidation step on a head whose latest verdict is `success`, so up to three. GitHub keeps at most 1000 statuses per SHA and context, so a head reaches the cap after about 333 runs (about 500 if the head never holds a `success` when a run starts). After that the `pending` write is refused, that head is not re-verified, the run exits 1 and the earlier verdict remains on the head, which may be stale. Because pull request events from any author start a sweep, an untrusted author can drive status writes toward that cap on opted-in heads; a head with an exempt success is opted in through its status. This is a limit, not handled.

## Compact comment display and compatibility

`local-validation show` renders a compact comment with the pinned AgentSCM icon and “AgentSCM · Local validation” heading, reported outcome, observed/expected check counts, omission count, repository and 12-character commit visible at first. Command results, coverage and environment, source details and signed machine-readable evidence are four closed disclosure sections in that order, so supporting Markdown renderers show them collapsed by default. The coverage section lists every signed omission, service availability, platform and toolchain. Missing services are environment facts; the renderer does not infer incomplete coverage without the repository policy.

The summary and disclosure markup are display only. The exact signed envelope and record bytes remain in their named fences, and the first-line marker still commits to the envelope digest. `verify` extracts those exact bytes while ignoring surrounding Markdown, so the compact layout does not change signatures, verification or adoption of legacy flat comments.

To replace an older flat presentation, rerun `local-validation post` for the same retained attestation. On GitHub it edits the posting user's existing comment with the same marker in place instead of creating another comment. Posting and the hosted verifier workflow are GitHub-only. The Markdown carrier and standalone verifier are forge-neutral, but no GitLab posting or verifier integration exists, and GitLab rendering or sanitization of this presentation has not been qualified.

## Compatibility of path-scoped fields

Recipes and policies that do not use `paths` or `exempt_paths` serialize as before and keep their digests. Decoding is strict, so an older AgentSCM binary rejects a recipe, policy or record that uses the new fields (`paths`, `exempt_paths`, `not_required`); an adopter that pins an AgentSCM version must upgrade it before using them. Adding `exempt_paths` to the policy or `paths` to the recipe changes the policy or recipe digest, so outstanding attestations stop matching.

## Trust boundary

- A valid signature proves only that the holder of a registered key signed bytes bound to that commit, tree and base. The execution basis is `worker_asserted`: nothing proves the commands ran as recorded.
- The signing user account and host are trusted. Recipe commands run as the signing user with `HOME` passed, so attested code can read `~/.config/gh`, the signing key, cargo configuration such as `.cargo/config.toml` aliases and anything else that user can read. The environment allowlist only avoids passing tokens through environment variables; it is not a sandbox. Never attest code you would not run as that user, and never attest third-party or fork code on a signing host.
- Anyone with `statuses: write` can post the same status context. The repository's required check is bound to the GitHub Actions integration, but this is not cryptographic proof that the status writer ran the verifier. Required-status configuration remains operator-owned.
- Policy, recipe and registry are read from the default branch, not from the PR.
- This repository's policy requires the PostgreSQL and S3 test services (`AGENTSCM_TEST_DATABASE_URL`, `AGENTSCM_TEST_S3_*`). A run without a service the policy requires is recorded and verifies as a failure; an absent service the policy does not require adds no service coverage omission.

## Maintainer workflow

1. Create a key with `agentscm agent-task key-generate` (owner-private file).
2. Enroll the public key in `.github/local-validation/registry.json` by a reviewed pull request. Only enrolled, unrevoked and unexpired keys verify; revoke by setting `revoked_at_ms` in a reviewed change.
3. On a clean checkout of the pushed PR head, start the PostgreSQL and S3 test services and use the commands below. Snapshot the trusted configuration from the fetched default branch even when the PR changes it. `run` has no defaults for the recipe, policy or registry; pass all three. Ctrl-C (SIGINT) cancels the running command's process group and signs a failure that records the command as `cancelled`; a second Ctrl-C exits immediately.
4. Verify the retained envelope against the same trusted configuration, then `local-validation post` it to the PR. Posting refuses if the PR head differs from the attested commit. Do not post statuses by hand.
5. The verifier workflow reports the status. Its first step sets a previous `success` on an open pull request head to `pending` before any setup. If `reconcile` cannot read or write something it exits 1 and leaves that head `pending`, or its previous status if the invalidating `pending` write itself was refused or uncertain; the next comment, push or daily run retries, or re-run the failed job. Report `pending` or `failure` as it is.

`verify` is forge-neutral and also runs standalone against a local Git checkout; its `--recipe` default, `.github/local-validation/recipe.json`, is relative to the current directory. `reconcile` is anonymous by default; private GitHub repositories require the explicit authenticated-fetch flag and canonical origin described above. The standalone `evidence-verifier` tool has not been exercised on these envelopes.

### Run, verify and post

In this repository, run `tools/attest-pr.sh [PR_NUMBER]` on a clean checkout of the pushed head. It does the steps below using the release the verifier pins, and starts disposable PostgreSQL and S3 containers from the images in `.github/workflows/ci.yml` when the service variables are unset. The issuer defaults to the signed-in GitHub login. The key is the file named by `AGENTSCM_LV_KEY`, or else `$AGENTSCM_LV_DIR/$ISSUER.ed25519`, or else `$AGENTSCM_LV_DIR/$ISSUER.key`. The binary refuses a symlinked or hard-linked key, or one whose folder is not owner-private, so point `AGENTSCM_LV_KEY` at the key rather than linking or copying it. With no key it exits 0 without signing or posting; any other failure exits nonzero and posts nothing. Tools the recipe selects for the change must be on `PATH`.

Attestations and `--with-lock` commands share a per-user, per-machine FIFO in `~/.agentscm/heavy-job-queue`, across repositories and worktrees. Arrival means completed registration under the queue mutex, not shell invocation time. Tickets run strictly in registration order, with no priority or overtaking: a blocked head keeps later jobs waiting. A head whose checkout is gone or unreadable can never run, so it leaves the queue, prints why and exits 1. This changes local admission only; the active full-head attestation recipe and required checks remain unchanged. To keep another full suite from overlapping an attestation, use `tools/attest-pr.sh --with-lock sh -c 'cargo nextest run --locked && cargo test --locked --doc'`. Optionally label a focused run with `--with-lock --kind focused COMMAND [ARG...]`; the default kind is `other`, and neither label changes priority.

Run `tools/attest-pr.sh --queue` to inspect the holder and ordered waiters. Status shows kind, escaped repository path, queue position and blocker, with holder PID and elapsed time since launch or waiter time since registration. A waiter has `pid=pending` until launch; the PID identifies the launched command's process group, not necessarily its remaining descendants. There is no ETA. A final `left` line names the most recent job that left because its checkout was gone or unreadable, with its repository and reason. While it waits, a waiter prints its position and the job, PID and repository at the head of the queue whenever they change, and the legacy lock's PID when that lock blocks it. Queue metadata and status omit command arguments. Status does not create a missing queue or remove stale entries; admission reclaims identifiable idle entries.

Only the head checks admission resources, retrying every second while blocked. `AGENTSCM_HEAVY_MIN_MEMORY_PERCENT` defaults to `35`: macOS uses `sysctl kern.memorystatus_level`, while Linux computes `MemAvailable / MemTotal` from `/proc/meminfo`. These are different metrics, not interchangeable measurements of free RAM. `AGENTSCM_HEAVY_MIN_DISK_BYTES` defaults to `10737418240` (10 GiB) available on the repository filesystem and, when set, the `CARGO_TARGET_DIR` filesystem (using an existing ancestor if needed). Failed resource probes block admission rather than permitting execution. Subprocess probes have a three-second timeout and 16 KiB output cap; queued commands themselves have no runtime timeout.

The lightweight standalone Rust supervisor is compiled before admission, without Cargo, and cached by source hash under `~/.agentscm/bin`. Bootstrap needs the pinned `rustc` and `shasum`; supervision also needs `ps`, with `sysctl` on macOS and `df` for disk probes. Compilation itself does not occupy a heavy-job slot. The wrapper lowers its priority with `renice`, inherited by children; Docker containers retain the daemon's priority. This is not evidence of flake resistance under load.

New wrappers also honor the legacy `~/.agentscm/attest-pr.lock`. Drain old wrappers before rolling out the queue: FIFO and descendant exclusion guarantees require all participants to use the new supervisor. An inherited slot descriptor and a dedicated command process group preserve exclusion while descendants remain after supervisor death; descendants that both leave the group and close the descriptor are unsupported. Cancellation forwards signals to the command group. Identifiable stale registrations and dead legacy PIDs can be reclaimed, but missing, malformed or otherwise unidentifiable state requires manual inspection when it cannot be tied to a recoverable registration. Slot locks use stable files; metadata is published by atomic rename, so interrupted writes retain the previous record and unpublished idle slots can be reclaimed. This does not establish durability across power loss. Inspect the recorded processes and queue state before recovery; never blindly delete a live queue or legacy lock. See [manual helper qualification](../contributor-testing.md#heavy-job-queue-helper) for coverage and limits.

When the recipe does not pass, the script posts nothing and exits 1. It prints where `run` kept the signed failure record and envelope in the state directory, which commands failed with the paths of their retained `<sha>.cmd<N>.stdout` and `.stderr` output, and the `local-validation show` command that renders the summary.

A new worktree per pull request has no `target/`, so every attestation compiles the workspace and its test binaries from scratch. To reuse build output, keep one dedicated validation checkout and move it to each pushed head of a same-repository pull request:

```sh
git fetch origin <BRANCH>
git checkout --detach FETCH_HEAD
tools/attest-pr.sh <PR_NUMBER>
```

Pass the PR number: a detached checkout has no branch for the script to look up the pull request from. The script and `run` treat a checkout as clean when Git reports no modified or untracked files; ignored files such as `target/` do not count. Later runs reuse the compiled dependencies and rebuild only crates whose inputs changed. `npm ci` deletes `node_modules` on every run, so the UI and docs steps gain nothing. `CARGO_TARGET_DIR` is on the environment allowlist, so a cache directory shared between checkouts also reaches the recipe's Cargo commands. Worktrees on one machine may share one such directory to avoid compiling every dependency once per worktree; concurrent builds then wait on Cargo's lock on it, and see the [cleanup caveat](../contributor-testing.md#focused-iteration) for `.agents/bound-target.sh`. The attestation does not record which directory was used. Reused output carries files written by earlier pull requests' build scripts and tests, and can hide a problem that only a clean build shows. Delete `target/`, or the `CARGO_TARGET_DIR` directory, before an attestation that needs to show a clean build. A warm cache does not make fork code safe to run: never attest it on a signing host.

The manual equivalent follows. This example uses the enrolled `boorad` issuer and conventional key location; set `AGENTSCM_LV_DIR` to another absolute private directory when needed. It requires an installed compatible `agentscm`, `gh`, `jq`, the recipe's tools and the service variables already exported. The example never prints private key bytes. Missing prerequisites, services, a dirty checkout or an unpushed head stop the example rather than silently skipping attestation.

```sh
(
set -eu
umask 077
cd "$(git rev-parse --show-toplevel)"
lv_root=${AGENTSCM_LV_DIR:-$HOME/.config/agentscm/local-validation}
lv_key="$lv_root/boorad.ed25519"
lv_state="$lv_root/agentscm-attestations"
lv_bin=$(command -v agentscm)
test -f "$lv_key"
test -n "${AGENTSCM_TEST_DATABASE_URL:-}"
test -n "${AGENTSCM_TEST_S3_ENDPOINT:-}"
test -n "${AGENTSCM_TEST_S3_BUCKET:-}"
test -n "${AGENTSCM_TEST_S3_ACCESS_KEY_ID:-}"
test -n "${AGENTSCM_TEST_S3_SECRET_ACCESS_KEY:-}"
test -z "$(git status --porcelain)"
lv_head=$(git rev-parse HEAD)
lv_pr=$(gh pr view --json number --jq .number)
test "$(gh pr view "$lv_pr" --json headRefOid --jq .headRefOid)" = "$lv_head"
git fetch origin main
lv_base=$(git rev-parse origin/main)
lv_tmp=$(mktemp -d)
trap 'rm -rf "$lv_tmp"' EXIT
for file in recipe policy registry; do
  git show "$lv_base:.github/local-validation/$file.json" >"$lv_tmp/$file.json"
done
mkdir "$lv_tmp/home"
printf '[core]\n\tautocrlf = false\n' >"$lv_tmp/home/.gitconfig"
lv_cargo=${CARGO_HOME:-$HOME/.cargo}
lv_rustup=${RUSTUP_HOME:-$HOME/.rustup}
HOME="$lv_tmp/home" CARGO_HOME="$lv_cargo" RUSTUP_HOME="$lv_rustup" \
  "$lv_bin" local-validation run --repo . \
  --config-dir .github/local-validation \
  --verifier-workflow .github/workflows/local-validation.yml \
  --recipe "$lv_tmp/recipe.json" --policy "$lv_tmp/policy.json" \
  --registry "$lv_tmp/registry.json" --key-file "$lv_key" --issuer-id boorad \
  --state-dir "$lv_state" --base-ref main --base-rev "$lv_base" >"$lv_tmp/result.json"
test "$(jq -r .outcome "$lv_tmp/result.json")" = pass
lv_sha=$(jq -r .envelope_sha256 "$lv_tmp/result.json")
git fetch origin main
git diff --quiet "$lv_base" origin/main -- .github/local-validation
"$lv_bin" local-validation verify --repo . --head "$lv_head" --base-rev origin/main \
  --repository github.com/agentscm/agentscm \
  --recipe "$lv_tmp/recipe.json" --policy "$lv_tmp/policy.json" \
  --registry "$lv_tmp/registry.json" \
  --envelope "$lv_state/$lv_sha.envelope.json" --record "$lv_state/$lv_sha.record.json"
gh auth token >"$lv_tmp/github-token"
"$lv_bin" local-validation post --state-dir "$lv_state" --attestation "$lv_sha" \
  --github-repo agentscm/agentscm --pr "$lv_pr" --token-file "$lv_tmp/github-token"
)
```

Use absolute key, state, Cargo and Rustup paths. The temporary `HOME` gives recipe fixtures a stable Git line-ending configuration without changing the user's Git configuration. `HOME`, `CARGO_HOME`, `RUSTUP_HOME` and `PATH` are allowlisted; `GIT_CONFIG_GLOBAL` is not. This reduces accidental host-configuration effects but is not isolation from candidate code running as the signing user.

If a PR changes the policy or recipe, its accepted pre-merge attestation still uses the current default branch's configuration. Qualify the candidate recipe separately and retain that result locally; do not post it before its policy lands, because a newer applicable attestation with a mismatched recipe can replace an older success with failure. After merge, new attestations use the newly trusted configuration. A configuration freshness or verification failure requires inspecting the change and rerunning, not changing the signed record.

## Multiple checks (experimental, unqualified)

A repository can report several independent local-validation checks, each with its own recipe, policy and commit-status context. This is implemented and tested against fakes only (#360). Friendly presentation on a real pull request and matching by a real ruleset have not been observed, and no release containing it has been cut, so treat it as experimental until it is qualified. Everything below describes the behavior in the repository source; an adopter's pinned release does not have it until a release that includes it is published and pinned.

### `checks.json` and layout

The config directory (`--config-dir`, default `.github/local-validation`) may hold an optional strict `checks.json`:

```json
{"schema_version":1,"checks":[{"name":"Unit tests","dir":"."},{"name":"Static","dir":"static"}]}
```

```text
.github/local-validation/
  checks.json
  registry.json        shared by every check
  policy.json          the "Unit tests" check (dir ".")
  recipe.json
  static/
    policy.json        the "Static" check
    recipe.json
```

Each entry reads `<dir>/policy.json` and `<dir>/recipe.json`; `registry.json` stays in the config directory. `name` is display text only. A check's identity comes from its policy alone: an optional `check_id` (`^[a-z0-9][a-z0-9-]{0,39}$`). Without `checks.json` the directory is exactly one legacy check with no name prefix, as before. The whole run fails closed with nothing written on: unknown fields, a `schema_version` other than 1, an empty list, more than 20 checks, an absolute `dir` or one containing `..`, duplicate identities, more than one policy without a `check_id`, a policy repository that differs from `--github-repo`, a symbolic link at `checks.json` (a dangling one is refused, not read as absent), `registry.json`, any component of `--config-dir` below `--repo` when a manifest is in use (components of `--repo` itself may be links), a check directory component, or a `policy.json` or `recipe.json`, a recipe whose digest differs from its policy, or a recipe with constituents under a policy without a `check_id`.

A grouped `static` recipe maps recipe command ids to constituents (policy `{"check_id":"static", ...}`; recipe excerpt):

```json
{"commands":[{"id":"format","argv":["npm","run","format:check"]},
             {"id":"md","argv":["npm","run","lint:md"]},
             {"id":"lint","argv":["npm","run","lint"]},
             {"id":"tsc","argv":["npm","run","typecheck"]},
             {"id":"doctor","argv":["npm","run","react-doctor"]}],
 "constituents":[{"id":"format","name":"Format","commands":["format"]},
                 {"id":"markdown","name":"Markdown lint","commands":["md"]},
                 {"id":"lint","name":"Lint","commands":["lint"]},
                 {"id":"typescript","name":"TypeScript","commands":["tsc"]},
                 {"id":"react-doctor","name":"React Doctor","commands":["doctor"]}]}
```

The independent unit recipe at the config root has an ordinary recipe with no `constituents`. The unit check keeps its policy with no `check_id` and the legacy context. Adopting a `check_id` for it later is a separate deliberate move: it is a new context with new evidence, the ruleset changes first, and it cannot roll back to an older binary while that policy is in place. A constituent needs a unique id (same charset as `check_id`), a name of 1 to 64 characters without control characters, and commands that are existing recipe command ids, each in at most one constituent. Commands in no constituent (setup, for example) are allowed. Constituents are part of the recipe digest, so they are bound through the policy into the signature.

### Context naming

| Context | Meaning |
|---|---|
| `agentscm/local-validation` | The legacy single check (policy without `check_id`). |
| `agentscm/local-validation/<check_id>` | A check's aggregate: success only if everything holds. |
| `agentscm/local-validation/<check_id>/<constituent_id>` | One constituent of that check. |

Status descriptions are `<Check>: <reason>` for the aggregate and `<Check>: <Constituent>: <reason>` for a constituent, using the manifest's names; a legacy check without a manifest keeps the old description unchanged. Descriptions are one line, control characters removed, capped at 140 characters. When a comment decided the verdict, `target_url` is that comment's GitHub URL; otherwise it is the run URL.

### Outcomes

| Outcome | State | Description (reason) |
|---|---|---|
| passed | success | Aggregate: `validated`. A constituent reports `passed`. |
| failed | failure | Aggregate, the first that applies: `command did not exit`, `command failed`, `capture incomplete`, `output truncated`, `required service missing`, `tree changed` (from the signed results), `incomplete run` (the commands differ from what the changed paths require), or `outcome not pass` (the signed payload outcome is not a pass). A constituent whose mapped command failed reports `failed`. |
| missing | pending | `no attestation for this head` |
| stale head | pending | `attestation is for a different head` (an attestation for this check exists, but not for this head) |
| stale policy | pending | `attestation predates the current policy` |
| expired | pending | `attestation expired` (older than the policy maximum age or no longer fresh; re-attesting helps) |
| key expired | pending | `attestation signing key expired` (the issuer key's own validity ended; re-attesting with that key does not help) |
| revoked | pending | `attestation signing key revoked`. A real revocation edits `registry.json`, which also changes the registry digest; the revocation is checked first and is the reason reported. |
| registry stale | pending | `issuer registry changed since attestation` (a registry change that does not revoke the signing key) |
| unverified coverage | failure | `coverage mismatch`: the signed coverage differs from the signed record |
| exempt / not required | success | `not required: only exempt paths changed` for the aggregate and every constituent; a constituent none of whose commands the changed paths require is `not required` |
| did not run | pending | `did not run: an earlier command failed` (a constituent whose required command never ran) |
| error | error | `clock uncertain` and similar: the verifier could not decide |

Evidence for another check never decides or colors this check's verdict or reason: it counts as missing. An unauthenticated comment cannot choose a reason either.

### Constituents come from signed results

A constituent's status is derived only from the signed per-command results in the record and the trusted recipe, never from labels or comment text. Each constituent is: not required when none of its commands is required by the changed paths; failed when a mapped result has a bad stop reason, a nonzero exit, truncated or incomplete output; passed when all its required commands are present and clean; did not run when a required command is absent from the results (the run stopped earlier). If the evidence has a structural problem (signature, identity, recipe or record mismatch, wrong `not_required` set, order departure, a tree that changed after the run, a required service missing, a coverage mismatch, or a payload outcome inconsistent with the results), no constituent is reported and every context inherits the check-level verdict. A signature proves that the holder of an enrolled key signed these bytes, not that the commands ran as recorded.

### Why statuses, not check runs

Commit statuses are written with `statuses: write`, the integration the existing required check already uses, and need no GitHub App. The reusable job needs exactly `contents: read`, `pull-requests: read` and `statuses: write`. A ruleset requires a status by context name, and may bind it to an integration: GitHub Actions, integration id `15368`. As already stated above, that binding is not cryptographic proof that the writer ran the verifier. `reconcile` sweeps the checks serially in manifest order in one process, because the job-level concurrency group keeps only the newest queued run and one caller per check would lose runs; API use (pull request, comment and fetch reads) therefore grows with the number of checks, up to 20.

### Unsupported

- Check runs (statuses only).
- Restricting a check to particular issuers: any enrolled issuer may attest any check.
- A separate workflow caller per check.
- Stale tombstones for retired contexts: an old context stays on old heads, where it is harmless once it is not required. On open heads the invalidation step resets its `success` to `pending`, where it stays.
- Replacing a context that a repository stops listing: nothing writes to it again.

A change to the config directory requires every command of every check, as for a single check. The `Invalidate stale successes` step resets every `success` among the contexts that are exactly `agentscm/local-validation` or `agentscm/local-validation/<name>[/<name>]` (names of `[a-z0-9-]`) to `pending` on each open head, ignoring look-alike contexts such as `agentscm/local-validation-foo`. A head opted into one check shows `pending` on the others: `no attestation for this head`.

Retired contexts: the step resets a retired context's `success` to `pending` on open heads, and it stays `pending` permanently. That is safe but yellow, because `reconcile` no longer owns a retired context and never writes it again. If the step cannot read or write the status, the old `success` lasts until the next run.

Read-failure limit: when the step's status read fails, prefixed contexts cannot be enumerated, so it writes `pending` to the legacy context only. In a repository where every check has a `check_id`, that legacy `pending` is a status nothing owns, and it opts the head into the family. No false `success` results, but the head carries a legacy `pending` until the head moves. The workflow is not changed for this.

Scale: invalidating first writes two statuses per context per head per sweep (the `pending` and then the verdict). With 7 contexts and 50 open heads that is about 700 writes. If GitHub rate limits the writes during invalidation, no verdict is written and the heads stay `pending` until a later run.

Hub reporting: the Hub reports a failing `agentscm/local-validation/...` context by name shape, not by ruleset membership, so a new-family context that is still non-required during migration can appear as an action. It reports one action per failing context. A retired context left in `failure` on an open head stays reported until the head moves. The legacy context and the Hub's own checks keep the existing "Required check" wording; named local-validation contexts read "Local validation check <name> reports <state> on pull request #<number>; fix or rerun it."

### Producing evidence for a check that failed

`reconcile` can only judge a failure that was posted. Post the failed attestation (`local-validation post`, which accepts any retained attestation) for a failed or mixed outcome to reach GitHub. `tools/attest-pr.sh` exits nonzero and posts nothing when the recipe does not pass, so a failing check shows as missing (`no attestation for this head`), not failed, until the failed attestation is posted.

### Migrating a single-check adopter

Do these in order, and stop at any step that does not behave as described.

1. Keep the existing policy and context unchanged, with no `check_id`, so outstanding evidence stays valid.
2. Only after a release that includes this behavior exists, bump the pinned release and the reusable workflow commit SHA in the caller.
3. Add `checks.json` with the existing check as `{"name":"Unit tests","dir":"."}` and the new `static` check in its own directory.
4. Produce static evidence on real pull requests and observe the new contexts as non-required. From a clean checkout, sign and post it with the check's own recipe and policy and the shared registry:

   ```sh
   agentscm local-validation run --recipe <config>/static/recipe.json --policy <config>/static/policy.json --registry <config>/registry.json --key-file <abs-key-file> --issuer-id <issuer> --state-dir <abs-state-dir> --config-dir <config>
   agentscm local-validation post --state-dir <abs-state-dir> --attestation <sha256> --github-repo OWNER/NAME --pr <n> --token-file <abs-token-file>
   ```

   `tools/attest-pr.sh` reads the root configuration only, so it cannot attest a subdirectory check and is left as it is.
5. Only then does a repository operator add the new contexts to the ruleset, bound to integration `15368`.
6. Only then remove the hosted checks that the new contexts replace.

Rollback: the operator removes the new contexts from the ruleset first, then removes `checks.json` or pins back. Removing a required context from the configuration before the ruleset strands every pull request on a check that is never written. Older binaries ignore `checks.json` and read the root `policy.json`, and they refuse a policy that has a `check_id`. Nothing edits branch protection or a ruleset automatically. Whether retired contexts change depends on the route. Pinning back to an older workflow only touches the legacy context, so the named contexts keep their last status. Removing `checks.json` while still on the new workflow resets a retired `success` to `pending` on open heads, where it stays. Either is harmless, because rollback removes those contexts from the ruleset first.

## Hosted CI and required checks

**GitHub's checks are the merge gate; the signed check is optional evidence.** The maintainer chose this because one local heavy-job queue could not keep up with the pull request load. `Merge batch gate` admits a pull request once its current Conventional PR title check and its own `static` and `tests` CI checks from GitHub Actions pass on the exact head; while they are queued or running admission stays pending, and a failed one refuses it by name. Admission is re-evaluated when CI finishes, so `gh pr merge <number> --squash` can be run right after opening the pull request: it enters the queue by itself once those checks pass, never with a red check. A signed `failure` still refuses admission; a missing, pending or `error` `agentscm/local-validation` status does not, and the admission summary shows which it was. Every merge batch runs `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, the default-profile nextest suite and the doctests on the combined source, so formatting, lints and Rust tests gate every merge.

Before a pull request enters the queue, hosted checks run on it: the `CI` jobs `static` (formatting, the release-file checks and Clippy) and `tests` (the default-profile nextest suite and doctests with PostgreSQL and S3), `Dependency audit` (job `cargo-deny`, both `cargo deny` checks), `Workflow lint` (job `zizmor`), `Documentation site` (job `build`, the documentation build), `Windows` (job `check`, a `cargo check` of the Windows build) and `Conventional PR title` (see [contributor testing](../contributor-testing.md#local-validation-attestations)). On matching pull requests `Installer` runs the Windows npm installer tests; its ShellCheck and Linux installer jobs run only by manual dispatch. Admission reads only `static`, `tests` and `Conventional PR title`; the other checks gate a merge only because a contributor reads them, so queue the pull request with `gh pr merge <number> --squash` once its one review is recorded and check the others before it lands. Do not merge `main` into the branch unless GitHub reports a conflict; the merge queue tests against `main`, and each merge reruns these checks. A signed check remains optional evidence of the recipe's result, and [test selection](#selected-tests-and-merge-batches-staged-unqualified) keeps that local run short.

The same routine checks can also run locally during iteration, and the signed recipe runs them when an attestation is run. `Dependency audit` and `Workflow lint` do not run on pushes to `main`, and `CI` runs only its `warm-cache` job there.

- No label selects hosted runs: they run on every pull request to `main`, and GitHub's approval policy applies to a first-time contributor's fork runs. Isolation comes from ephemeral runners, read-only tokens and no secrets. `gh workflow run ci.yml --ref <branch>` (or another workflow's file) reruns a workflow on a same-repository branch on demand; match the run's `headSha` to the pull request head. A hosted run does not publish a local-validation attestation, and fork authors do not run fork code on a signing host. Routine path-filtered workflows run only when their paths match. Inspect the admitted workflow runs rather than treating a skipped check as coverage.
- Windows npm installer tests remain automatic for matching installer paths on pull requests and `main`. Windows build/tests and musl/macOS release-target builds run nightly on `main` and manually, and release automation dispatches them once on the release branch. Hub container end-to-end runs only in the Release workflow, outside the signed routine recipe, and [gates publication of each tag](../releasing.md#hub-release-qualification). A successful PR attestation does not imply Hub end-to-end execution. `Container` still runs on every push to `main`, and `Execution live` on pushes to `main` that match its path filter. Platform jobs establish their own coverage; a local host pass does not qualify them.
- `Documentation site` audits, builds and checks the site on every pull request and on manual dispatch, and builds and checks its artifact on matching `main` pushes; only `main` pushes publish. Release automation and tagged release qualification, PR-title validation and the local-validation verifier remain hosted.

A pull request without an enrolled key or required services needs no attestation; its hosted checks are its validation. Hosted results remain separate from `agentscm/local-validation`; they never manufacture a signed local success. A maintainer may deliberately review and adopt trusted changes into a same-repository branch and new pull request before signing. Moving code between branches alone establishes no trust; never run unreviewed fork code on a signing host. There is no automatic weekly dependency audit: run the local audits periodically for new advisories even when no source changes select them.

The operator-managed `main` ruleset requires the merge queue, with `Merge batch gate` from the GitHub Actions integration as its only required check. On a PR head, that check's admission step requires a passing `Conventional PR title` and passing `static` and `tests` CI checks, and refuses a signed `agentscm/local-validation` failure; a missing, pending or `error` attestation status does not block, and the other hosted checks are not read. `CI / static` and `CI / tests` are enforced through admission and must not be made required checks themselves: they do not run on merge groups, so requiring them would stall the queue. On the merge group it runs the default-profile suite (see [selected tests and merge batches](#selected-tests-and-merge-batches-staged-unqualified)). The existing administrator bypass, signing rules and other protections remain in place. These settings are separate from committed workflow files. Workflow syntax and local command checks do not establish live GitHub event scheduling, private-repository behavior or measured cost savings.

GitHub author associations can differ by API viewer, so signed-comment discovery does not depend solely on `MEMBER` visibility. The fallback requires current enrolled issuer trust, freshness, policy and artifact bindings and the exact repository, head and base; arbitrary contributor markers, invalid signatures and unrelated records do not opt a head in. It authenticates discovery only: the final verdict still fetches Git and independently checks the tree, merge-base and required commands. Authenticated failures remain eligible so they can replace old successes. The same eligibility rules guard the final comment fingerprint.

The comment-event workflow filter remains limited to recognized forge associations for compute-abuse control. A signed comment whose event itself has a weaker association may wait for an admitted PR, push or daily run. The discovery fallback is fixture-qualified; a verifier still built from an older default-branch revision must receive this fix through the maintainer-controlled merge path before it can recognize that fallback. A green workflow job that writes no attestation status records no evidence.

## What invalidates an attestation

- A new head commit or tree, or a different merge-base or base branch. A base ref recorded as `main` and one recorded as `refs/heads/main` name the same branch, so `reconcile` and a Hub summary both accept either form.
- A change to the policy, recipe or registry. The verifier re-runs on pushes to `main` that touch the verifier inputs, and daily, so an aged-out attestation's `success` is replaced. A run writes nothing for a head if the pull request's head, base or trusted attestation comments changed while it ran; the newer run owns the verdict.
- A change to the default branch's verifier configuration directory (`--config-dir`, which must be relative to `--repo`) after the checkout. Before each write `reconcile` re-fetches `origin/<base>` and compares that directory's tree with the checkout's `HEAD`; if they differ it writes nothing for that head, logs that a newer run owns the verdict, counts no error and stops processing further heads (they stay `pending`); if the fetch or a read fails the head stays `pending` and counts as an error. Before any request `reconcile` refuses (exit 2, nothing written) a `--config-dir` that is unsafe, cannot be read at `HEAD`, or has uncommitted or untracked changes, because the guard compares `HEAD`. This covers the configuration only: a change to AgentSCM's own `src/**` verifier code is covered by the queued push run, not by this guard.
- Age beyond the policy maximum.

## Limits

- The first step, `Invalidate stale successes`, resets a `success` to `pending` before checkout, toolchain, build and install, so a failure in any of them cannot leave a stale `success`. Limits: if the listing fails, statuses are unchanged and an earlier `success` can remain visible until the next admitted event or daily run retries. A write refused for one head (for example at the status cap) is reported and leaves that head's `success` in place, but the other heads are still reset and `reconcile` still runs. `failure` and `error` are deliberately not reset. A failed status read sets `pending` anyway, which opts that head in for good, because `reconcile` treats any status in this context as opt-in. A force-push back to an earlier SHA, or a SHA shared with another pull request, can carry a `success`; the step resets those too. Every admitted run now holds `success` heads at `pending` for the whole setup and build time, not only during reconcile, which affects auto-merge and merge queues waiting on that status. The step is tested only against a fake `gh`, not on live GitHub.
- The status is attached to the commit, so PRs that share a head commit (for example one branch opened against two bases) share it; that case is unsupported.
- A base change (`pull_request_target` `edited`) runs the verifier, so the reconciled base is refreshed promptly. A PR retargeted away from `--base` keeps its last status on that head, including an exempt success, which `reconcile` no longer updates.
- Pull requests are read in bounded pages (30 pages of open pull requests, 10 of comments per pull request); a larger listing fails closed with exit 1. Runs process pull requests serially within the 30-minute job and the token rate limit, which is practical for tens of open PRs, not hundreds.
- An aged-out (expired) `success` is replaced by the next run, at the latest the daily one, so within about a day of expiry.

Advancing the base branch tip does not invalidate it; only the merge-base is bound. The base tip is deliberately not bound, and the tests ran on the PR head, not on the merge result. The maintainers accept this limit.

## Coverage omissions

A command skipped by `paths` is listed as `not required: <id>`. Missing PostgreSQL or S3 adds a service omission only when the policy requires that service. Comments preserve all signed omissions, including service omissions in historical attestations, regardless of current policy. Every attestation records these as not covered: ignored tests, Windows, container smoke, hub end-to-end and live execution. Hosted CI provides the platform and runtime coverage described above. Hub end-to-end runs separately, in the Release workflow before each tag publishes ([releasing](../releasing.md#hub-release-qualification)).

## Not done

Routine hosted jobs run on every pull request and on manual dispatch, independent of any attestation. Required-status enforcement does not prove execution or remove the existing administrator bypass. Fake-provider tests remain the evidence for path-scoped, exempt-path and adversarial reconciliation cases; one successful public-PR signing and verification run does not qualify private acquisition, every event route or all failure recovery behavior.

## Adopting in another repository

Qualify adoption separately in each repository. Synthetic tests cover fake GitHub API behavior, real local bare Git transport, hostile checkout/global Git configuration, canonical-origin refusal, authenticated command construction and secret non-persistence. They do not exercise live private-repository credentials, TLS behavior, HTTP redirects or transport timeouts, so authenticated private fetch remains unqualified against GitHub. Syntax checks and local workflow runners do not qualify GitHub Actions scheduling or concurrency behavior.

1. Add `.github/local-validation/policy.json` with `repository` (`github.com/OWNER/NAME`), `recipe_sha256`, `required_services` set to `{"postgres":false,"s3":false}`, `max_age_seconds` and `epoch`, and `registry.json` with the maintainer's enrolled public key. Create keys and enroll them as in the maintainer workflow above.
2. Add a recipe. For a Bun repository:

```json
{
  "recipe_id": "bun-gate-v1",
  "dependency_files": ["bun.lock", "package.json"],
  "toolchain_probes": [["bun", "--version"]],
  "commands": [{ "id": "test", "argv": ["bun", "test"], "timeout_secs": 600 }]
}
```

Set the policy's recipe digest to the new recipe's digest.

3. Add the caller workflow below. It pins `0.2.1` and its tag's full commit SHA; to use another release, change both to an exact published SemVer and the full commit SHA that contains `.github/workflows/local-validation-reconcile.yml`. Do not use `latest`, a tag, a branch or a version range.

```yaml
name: Local validation

on:
  issue_comment:
    types: [created, edited, deleted]
  pull_request_target:
    types: [opened, synchronize, reopened, edited]
  push:
    branches: [main] # replace when the repository's default branch has another name
    paths:
      - ".github/local-validation/**"
      - ".github/workflows/local-validation.yml"
  schedule:
    - cron: '17 6 * * *'

permissions:
  contents: read
  pull-requests: read
  statuses: write

jobs:
  reconcile:
    uses: agentscm/agentscm/.github/workflows/local-validation-reconcile.yml@5cd629e46a895655a404ccb5baa33e30859dfdb8
    with:
      release-version: 0.2.1
      config-dir: .github/local-validation
      verifier-workflow: .github/workflows/local-validation.yml
      github-authenticated-fetch: false
```

The reusable workflow runs the same `Invalidate stale successes` step first, so a caller gets it only by pinning a reusable-workflow commit SHA that includes it. The caller supplies all triggers; the reusable workflow owns the trusted-comment/base-change filter, repository-wide job concurrency and full sweep. Do not add the same concurrency group to the caller. Each admitted run checks out only the caller's default branch with full history and `persist-credentials: false`; it never checks out, builds or runs a pull request head, recipe, script or artifact. The reusable job has only `contents: read`, `pull-requests: read` and `statuses: write`, accepts no PAT, GitHub App, OIDC or `secrets: inherit` input, and installs the exact npm package outside the caller checkout with lifecycle scripts disabled. The install runs `local-validation reconcile --help`, which reaches the verified binary installer; `npx agentscm --version` would only print the npm package version and is not an installation or provenance check.

For a canonical private GitHub repository, set `github-authenticated-fetch: true`. This does not introduce another credential: the verifier reuses the same job-scoped `github.token` selected for the GitHub API and exposes it to Git only for the isolated canonical HTTPS fetch commands. The default is `false`. Live private acquisition, redirects and timeouts remain unqualified.

If the caller file or configuration directory has another name, update its `push.paths`, pass the same `config-dir` and `verifier-workflow` values above, and pass those exact trust inputs when producing the attestation:

```sh
agentscm local-validation run \
  --config-dir .github/local-validation \
  --verifier-workflow .github/workflows/local-validation.yml \
  --recipe .github/local-validation/recipe.json \
  --policy .github/local-validation/policy.json \
  --registry .github/local-validation/registry.json \
  --key-file KEY --issuer-id ID --state-dir DIR
```

The verifier workflow path is always a trust input; a custom path is not exempt from commands or status reconciliation.

### Source-build fallback

New adopters should use the pinned caller above. This fallback stays only until this repository's pinned verifier has been exercised on real pull requests, and is then due for removal. It preserves the same triggers, trusted-comment/base-change filter, repository-wide job concurrency and full-sweep behavior. The sample's first step, `Invalidate stale successes`, is the same script as in the reusable workflow. The AgentSCM source pin `24cf76705bcbbac284fbcb18646d225f911b39a2` contains `reconcile`, path-scoped recipes, exempt paths and the opt-in authenticated fetch boundary, but not the reusable prebuilt-release workflow. This fallback is not an automatic mode of the reusable workflow and must be removed deliberately after published-release qualification.

```yaml
name: Local validation

on:
  issue_comment:
    types: [created, edited, deleted]
  pull_request_target:
    types: [opened, synchronize, reopened, edited]
  push:
    branches: [main]
    paths:
      - ".github/local-validation/**"
      - ".github/workflows/local-validation.yml"
  schedule:
    - cron: '17 6 * * *'

permissions: {}

jobs:
  reconcile:
    concurrency:
      group: local-validation
      cancel-in-progress: false
    if: ${{ (github.event_name != 'pull_request_target' || github.event.action != 'edited' || github.event.changes.base) && (github.event_name != 'issue_comment' || (github.event.issue.pull_request && (startsWith(github.event.comment.body, '<!-- agentscm-local-validation:v1 ') || (github.event.action == 'edited' && startsWith(github.event.changes.body.from, '<!-- agentscm-local-validation:v1 '))) && contains(fromJSON('["OWNER","MEMBER","COLLABORATOR"]'), github.event.comment.author_association))) }}
    runs-on: ubuntu-latest
    timeout-minutes: 30
    permissions:
      contents: read
      pull-requests: read
      statuses: write
    steps:
      - name: Invalidate stale successes
        shell: bash
        timeout-minutes: 5
        env:
          GH_TOKEN: ${{ github.token }}
          REPO: ${{ github.repository }}
          DEFAULT_BRANCH: ${{ github.event.repository.default_branch || github.ref_name }}
          RUN_URL: ${{ github.server_url }}/${{ github.repository }}/actions/runs/${{ github.run_id }}
        run: |
          set -euo pipefail
          # A listing error or an invalid head SHA fails the step before any write. Pagination is bounded by the step timeout.
          heads=$(gh api -X GET "repos/$REPO/pulls" -f state=open -f base="$DEFAULT_BRANCH" -f per_page=100 --paginate --jq '.[].head.sha' </dev/null)
          # Validate every line before any write; a jq null prints as "null" and fails here.
          if [[ -n "$heads" ]] && printf '%s\n' "$heads" | grep -qvE '^[0-9a-f]{40}$'; then
            echo "unexpected head SHA in the pull request listing" >&2
            exit 1
          fi
          count=0
          failed=0
          # The legacy context and the family under agentscm/local-validation/<check>[/<constituent>]. Context
          # names are API data: match them against this bound, quote them, and pass them only to gh -f.
          family='^agentscm/local-validation(/[a-z0-9-]+){0,2}$'
          for sha in $(printf '%s\n' "$heads" | sort -u); do
            # --paginate reads every page of the combined status, which has at most one entry per context.
            # No matching success means the head never opted in or is already blocking. A failed read is
            # "unknown": prefixed contexts cannot be enumerated, so write pending to the legacy context only
            # (reconcile invalidates the prefixed ones once setup succeeds), because a stale success is worse
            # than an extra pending.
            targets=()
            if out=$(gh api -X GET "repos/$REPO/commits/$sha/status" -f per_page=100 --paginate --jq '.statuses[] | select(.context == "agentscm/local-validation" or (.context | startswith("agentscm/local-validation/"))) | [.context, .state] | @tsv' </dev/null); then
              while IFS=$'\t' read -r context state; do
                # Only success can satisfy a required check. Writing to a context that is absent would opt
                # the head in forever; pending, failure and error already block merging.
                if [[ "$state" == success && "$context" =~ $family ]]; then
                  targets+=("$context")
                fi
              done <<< "$out"
            else
              echo "::warning::could not read the status of $sha; setting the legacy context to pending anyway"
              targets=(agentscm/local-validation)
            fi
            for context in ${targets[@]+"${targets[@]}"}; do
              if ! reply=$(gh api -X POST "repos/$REPO/statuses/$sha" -f state=pending -f context="$context" -f description='setup started; re-verifying local validation' -f target_url="$RUN_URL" --jq .state </dev/null); then
                echo "::error::failed to set $sha $context to pending"
                failed=$((failed + 1))
                continue
              fi
              if [[ "$reply" != pending ]]; then
                echo "::error::unexpected reply writing status for $sha $context: $reply"
                failed=$((failed + 1))
                continue
              fi
              echo "$sha $context: -> pending"
              count=$((count + 1))
            done
          done
          echo "set $count stale success(es) to pending; $failed failure(s)"
          # Exit 0 even after per-head failures so setup and reconcile still run; reconcile retries and reports its own errors.
          exit 0
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          ref: ${{ github.event.repository.default_branch || github.ref_name }}
          fetch-depth: 0
          persist-credentials: false
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          repository: agentscm/agentscm
          ref: 24cf76705bcbbac284fbcb18646d225f911b39a2
          path: agentscm-src
          persist-credentials: false
      - run: rustup toolchain install
        working-directory: agentscm-src
      - uses: Swatinem/rust-cache@6323deb102c322ba6fcbdcafc7e3dddab59af2b6 # v2.9.2
        with:
          workspaces: agentscm-src
      - run: cargo build --locked --release --bin agentscm
        working-directory: agentscm-src
      - name: Reconcile statuses
        env:
          AUTHENTICATED_FETCH: "false"
          BASE: ${{ github.event.repository.default_branch || github.ref_name }}
          GH_TOKEN: ${{ github.token }}
          REPO: ${{ github.repository }}
          RUN_URL: ${{ github.server_url }}/${{ github.repository }}/actions/runs/${{ github.run_id }}
        run: |
          set -euo pipefail
          args=(
            local-validation reconcile
            --github-repo "$REPO"
            --base "$BASE"
            --config-dir .github/local-validation
            --repo "$GITHUB_WORKSPACE"
            --verifier-workflow .github/workflows/local-validation.yml
            --target-url "$RUN_URL"
          )
          if [[ "$AUTHENTICATED_FETCH" == "true" ]]; then
            args+=(--github-authenticated-fetch)
          fi
          # Every admitted run sweeps all open PRs, so the latest queued run is enough.
          agentscm-src/target/release/agentscm "${args[@]}" </dev/null
```

Set `AUTHENTICATED_FETCH` to `true` only for the canonical private GitHub case described above. The fallback builds only the exact pinned AgentSCM source and reads only the caller's default-branch configuration; pull request code is fetched as inert Git data and is never checked out or run.

The job-level concurrency placement is security-relevant. A workflow-level group is entered before the `if:` is evaluated, so an ignored comment run could supersede the pending eligible run and then do nothing. GitHub keeps only the newest pending run in a group even with `cancel-in-progress: false`; full sweeps prevent a run for one pull request from superseding another pull request's only reconciliation.

## Selected tests and merge batches (staged, unqualified)

The optional `test_selection` command field supports deterministic, forge-neutral test selection. It is implemented in Rust independently of GitHub queue orchestration. This repository's active recipe still runs the full Rust gate: it has no selection rules, and its published producer/verifier pin must be upgraded before a recipe uses the new field. The GitHub adapter workflows are committed preparation, not evidence that a merge queue is enabled or qualified. GitLab merge trains and Codeberg landing adapters are not implemented or qualified.

The intended three tiers are:

1. PR development: formatting, Clippy and selected nextest tests, plus the existing path-selected documentation, audit and installer checks. Unmapped or shared changes run the full Rust suite. A Markdown-only change retains the existing documentation-only checks.
2. Merge batch: one full Rust nextest suite and separate doctests on GitHub's exact combined `merge_group.head_sha`, with PostgreSQL and S3. Two individually passing PR heads can fail together; PR-head evidence never authorizes a different combined tree. GitHub owns queue retries, splitting and landing; AgentSCM does not merge branches or operate a local train.
3. Release: the separate platform, artifact and Hub qualification in [releasing](../releasing.md). Neither a filtered pass nor a batch Rust pass establishes Windows, container smoke, Hub end-to-end or live execution coverage.

### Selection contract

A reviewed recipe may add this field to its existing nextest command, keeping `argv` exactly `cargo nextest run --locked`, optionally with `--manifest-path <dir>/Cargo.toml` and then `--workspace` before `--locked` for a workspace below the repository root:

```json
{
  "id": "nextest",
  "argv": ["cargo", "nextest", "run", "--locked"],
  "timeout_secs": 3600,
  "test_selection": {
    "rules": [
      {"path": "tests/integration/git_collisions.rs", "filter": "test(/^git_collisions::/)"},
      {"path": "tests/integration/local_validation.rs", "filter": "test(/^local_validation::/)"},
      {"path": "src/local_validation/*", "filter": "test(/^local_validation/)"}
    ]
  }
}
```

This is an example, not the repository's active configuration. A rule pairs a reviewed nextest expression with an exact repository path, or with every path that starts with the same text when the rule path ends in `*` (`src/hub/*` for a directory, `tests/integration/hub_*` for a family of files). An exact rule wins over a prefix rule, and the longest matching prefix wins over shorter ones. Start with individually modified integration modules after inspecting their callers and shared helpers; a matching filename alone does not establish sufficient coverage. The product accepts explicit reviewed mappings for other files, but does not infer a mapping from names.

Existing command `paths` first decide whether a command is required. Selection changes only a required command's argv, and maps only the changed paths those `paths` cover: a path outside them cannot require the command, so it neither widens the run nor counts as unmapped or non-modified. Trust and shared inputs are checked across the whole change, wherever they sit relative to the command's `paths`. When every covered path is a mapped modification, its filters are sorted, deduplicated and joined with OR, then passed as one `-E` argument. An empty change, an unmapped path, any added/deleted/renamed/type-changed path, a trust input or a built-in shared input retains the full command. Built-in shared inputs, relative to the repository root, are `Cargo.*`, `build.rs`, `.config/`, `tests/integration/common/` and the integration runner `main.rs`. A recipe whose workspace sits below the root declares its own `shared_paths` in rule syntax (for example `["engine/Cargo.*", "engine/build.rs", "engine/.config/*", "engine/tests/integration/common/*", "engine/tests/integration/main.rs"]`), and must when `argv` names a `--manifest-path` below the root; they replace the built-ins entirely, so list every input that feeds all tests. With `"allow_add_delete": true`, an added or deleted path that maps to a rule is selected like a modification (Git reports a rename as a deletion and an addition); a type change still retains the full command. Keep the integration runner `main.rs` in `shared_paths`, so adding a test module still runs the full suite. Both fields are omitted from the serialized recipe when absent, so existing recipe digests do not change. A direct `cargo nextest run` runs from the repository root: rustup does not read a nested `rust-toolchain.toml`, and no wrapper checks the nextest version or test services, so pin those through the recipe's toolchain probes and environment. Non-UTF-8 paths or observations beyond the bounded path budget fail observation explicitly; they never yield an accepted reduced run.

The signed record's `selections` binds command ID, typed reason (`selected`, `unmapped_path`, `non_modified_path`, `trust_input`, `shared_input` or `empty_change`), the sorted changed paths the command's `paths` cover, filters and effective argv. A reduced run carries a coverage omission and its comment displays the selection. `verify` and `reconcile` independently derive the selection from observed Git source and the trusted recipe, then compare it with the record and command results. A signed worker claim does not become selection authority. Absent selection fields retain legacy serialized bytes; strict older binaries reject the new fields. Producer and verifier must run the same release: an older binary derives a different selection for prefix rules or for paths outside a command's `paths`, and rejects `shared_paths`, `allow_add_delete` and the `--manifest-path`/`--workspace` argv.

### GitHub adapter and activation

`merge-admission.yml` runs trusted workflow-source scripts only; it never checks out PR source or downloads PR artifacts. A pull request's own event (opened, reopened, synchronize, edited, ready for review) first marks its current head pending, as a fresh `Merge batch gate` check run and commit status, in a concurrency group per pull request. A sweep then decides every open default-branch pull request, one sweep at a time in a single shared group. It accepts only the latest legacy `agentscm/local-validation` status from the GitHub Actions bot, and the Conventional PR title, `static` and `tests` checks from the GitHub Actions app; CI checks are matched by name, app and exact head SHA, so a same-named check from another app or a run on an older head never counts, and the newest run of each name decides, so a run cancelled by a rerun on the same head does not block. It also validates the current title with the existing trusted title validator, and re-reads head, base and title before publishing. It reports the same result as a `Merge batch gate` commit status, because GitHub stops counting an API-created check run once a later event on the same head, such as an edit or ready for review, starts newer check suites. Statuses are capped at 1,000 per head and context, so the status is written only when it changes, and set pending only on the pull request's own events. The status is written before, and independently of, the check run. A sweep keeps one gate check run per head and outcome: it updates the newest one while it is in progress, leaves a completed one that already says the same, and starts a new one when a completed run's outcome changes, so it never reopens a completed run. A missing, untrusted, queued or running title, `static` or `tests` check stays pending; a failing one or a signed local `failure` refuses admission, while a missing, pending or `error` local status does not. The completion of the local-validation workflow, the title workflow or CI starts a sweep; their start does nothing, because no outcome can change until they finish. A sweep reads with a fail-closed 500-record pagination bound. A CI run on push to `main` or on schedule is skipped in its own concurrency group, so it cannot replace a queued sweep. A newer sweep may replace a queued older one, which loses nothing because each re-reads every pull request; a pull request's own run can no longer replace a queued sweep. These identity checks preserve the existing GitHub Actions trust boundary; they do not prove which workflow wrote a status.

`merge-batch.yml` reports the same check name, `Merge batch gate`, from an aggregate job on the exact group SHA that fails unless lint (formatting and Clippy), the test build with the doctests, and three service-backed nextest shards, which run in parallel, all passed. A CI job on each push to `main` warms the Rust cache those jobs restore. The merge batch's checkout does not persist credentials and its permissions are read-only. The PR admission check means the PR can enter the queue; only the group check qualifies combined source. The existing Hub-native single-entry queue feature is a separate experimental interface and is not used by this adapter.

Activate in reviewed stages:

1. Merge and publish a compatible AgentSCM binary. Follow [published acquisition and pin qualification](../releasing.md#activating-the-reusable-local-validation-workflow), then upgrade the producer/verifier pin together. Keep the current full-head recipe and required checks throughout bootstrap.
2. Qualify admission and group checks on real PRs with the full-head recipe still active. Exercise late evidence, failed/pending/untrusted prerequisites, head/base/title movement, API errors, combined semantic failures and queue retry/splitting. Confirm the check identity and exact group SHA. API failure after pending creation leaves admission blocked; failure to create that pending check cannot guarantee invalidation of an older success and requires operator investigation.
3. In an operator-controlled ruleset change, require GitHub's merge queue and the `Merge batch gate` check from GitHub Actions. Replace the legacy local-validation and title required contexts only once the admission gate is observed enforcing both: those legacy workflows are PR-head-only and requiring their contexts on group commits stalls the queue. Preserve reviews, signing, permissions and bypass restrictions. Do not require a batch gate while allowing direct PR merges to bypass the queue.
4. Only after the full group gate is enforced, add reviewed test mappings to the recipe and update its policy's recipe digest. Qualify a real filtered PR and shared/unmapped full fallbacks, then verify the combined group receives a fresh full-suite result. Configuration changes invalidate prior attestations.

Stage 3's ruleset change is in effect: the default branch requires the merge queue, and `Merge batch gate` is its only required check. It was applied before the pin upgrade because the full-head recipe needs no newer binary; its first real group runs complete stage 2's qualification. The pin upgrade and test mappings (stages 1 and 4) are still pending, so #369's deployment acceptance remains open and the active recipe keeps the full Rust gate. To roll back, restore the full-head recipe and qualify its accepted attestations before reverting the ruleset to the legacy required contexts; never remove batch enforcement while relying only on filtered PR evidence.

Contributors without a signing key follow [focused iteration](../contributor-testing.md#focused-iteration): report focused results during development and rely on the hosted checks for the final head; no attestation is needed. Hosted checks do not mint an accepted local attestation. No fork code may execute on a signing host.
