---
title: "Contributor testing"
---

# Contributor testing

The preferred full test gate uses nextest for unit and integration tests, followed by Cargo's doctest runner because nextest does not run doctests:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo nextest run --locked
cargo test --locked --doc
```

Install the version required by `.config/nextest.toml` so local and CI behavior stays reproducible:

```sh
cargo install cargo-nextest --version 0.9.148 --locked
```

On macOS or Linux, also compile the Windows build before pushing a change that touches `#[cfg(unix)]` code or calls into a Unix-only module (`client_plugin`, `client_setup` and others). The gate above only compiles the host platform, so these mistakes otherwise surface in the `Windows` workflow's `check` job on the pull request, or in its nightly `windows` job. `tools/windows-check.sh` compiles what that job compiles, with warnings as errors, and checks the library, the binary and `--test integration`; the Windows test set is the modules in `tests/integration/main.rs` declared without `#[cfg(unix)]`. It needs the target and a MinGW C compiler once:

```sh
rustup target add x86_64-pc-windows-gnu
brew install mingw-w64   # Debian/Ubuntu: apt install mingw-w64
tools/windows-check.sh
```

It checks compilation only; Windows test behaviour is still CI's job. It builds into `target/x86_64-pc-windows-gnu`, which takes several GB; delete it with the rest of `target` when space is tight.

`.agents/bound-target.sh` finds `engine/Cargo.toml` in the main and current checkouts, falling back to root `Cargo.toml`. It runs `cargo clean` when a target exceeds `AGENTSCM_TARGET_LIMIT_GB` (15 GiB per cache by default). It also bounds shared local-validation target caches under `~/.cache/agentscm` (15 GiB each and 45 GiB combined by default) and skips caches held by active builds. `/implement` runs the script. To inspect sizes or preview evictions, run it with `--report` or `-n`, respectively.

`[profile.test]` in `Cargo.toml` sets `incremental = false`, so test builds (nextest, doctests and local validation) do not write `target/debug/incremental`. A gate run builds each revision once, and before this setting incremental state was about 60% of the gate's `target` size. `cargo clippy` and interactive `cargo build`/`cargo check` use the dev profile and still keep incremental state.

The nextest profile disables fail-fast and retries. It writes JUnit output to `target/nextest/default/junit.xml`, including ignored tests as skipped rather than treating them as executed. The default profile's `default-filter` leaves out 28 slow tests that never failed in hosted runs, so pull request and merge-batch runs skip them; `--profile nightly` runs every test, and the upstream development repository's CI runs it on each push to its `main` and nightly. To run one of those tests by hand, add `--profile nightly` or `--ignore-default-filter`. The `backend_s3` tests (the `backend_s3` module of the `integration` test binary) are limited to one process because its tests share an in-process `CreateBucket` mutex. This limit does not serialize unrelated tests, internal concurrency within one test or separate nextest invocations; do not run multiple suites against the same bucket concurrently.

PostgreSQL fixture tests run in parallel. Each one creates its own database on the server that `AGENTSCM_TEST_DATABASE_URL` names, creates a fresh schema inside it, and drops the database when it finishes. The store's migration and event advisory locks are database-wide, so tests whose schemas shared one database used to wait on each other's locks until the store's five-second lock timeout expired; they ran in a serial `hub-postgres` test group for that reason. The configured role therefore needs `CREATEDB`, and the server needs PostgreSQL 13 or later for `DROP DATABASE name WITH (FORCE)`, which ends connections a test left open. A test killed before its cleanup leaves a `hub_t_*` or `status_t_*` database behind on a long-lived server.

The `two_git_worktrees_*` cases in the `hub_workspace_execution` module share a test group
limited to two concurrent processes. These cases each run a Hub, Git worktrees,
collectors and subprocess fixtures; overlapping the whole family can exhaust the
local fixture's existing HTTP deadline. The group bounds that resource load while
preserving the tests' deadlines, assertions and zero-retry policy. Other cases in
the `hub_workspace_execution` module remain outside this group.

Quickstart's Docker fixture uses a tracked executable launcher and per-test script
data under its temporary HOME. The Hub workflow fixture uses the tracked Python
Docker fixture, with a sidecar beside each fake Unix socket selecting that daemon's
state directory. Keep those tracked fixtures executable; rewriting a new executable
for each test can add host startup latency to the existing probe deadlines.

## Integration test layout

Top-level integration tests are one test binary, `integration`, built from `tests/integration/main.rs`; the crate links once instead of once per file. Add a new integration test as `tests/integration/<name>.rs` and declare it in `main.rs` with `mod <name>;` (a guard test fails when a file is not declared). Tests are named `<name>::<test>`, so select them with `-E 'test(/^<name>::/)'` under nextest, or `cargo test --locked --test integration <name>::` under Cargo. Cargo's filter is a substring match (`sync::` also selects `hub_sync::`), while `-E 'test(/^<name>::/)'` selects exactly one module. Helpers shared by several modules are declared once in `main.rs` and imported with `use crate::<helper>;`; `tests/support/` holds fixture sources and scripts that modules include or run, and `tests/fixtures/` holds data. Only the modules in `main.rs` without `#[cfg(unix)]` build on Windows, and the `windows` CI job runs them with `--test integration`. A file placed directly in `tests/` still builds as its own binary, which is rarely wanted. The one deliberate exception is `tests/setup.rs` (select it with `-E 'binary(setup)'`): its tests package the running test executable, which must stay under the 128 MiB bundle limit, so it cannot be part of the large `integration` binary.

## Focused iteration

During implementation, select tests from the behavior that changed, its callers and its failure paths. A filename or similarly named test alone is not enough evidence. Nextest filter expressions make the selected scope explicit:

```sh
cargo nextest run --locked -E 'test(/^git_collisions::/)'
```

Record the command and the selected scope. For a two-line deletion of test diagnostics, rerun the affected tests during iteration and retain unchanged check evidence with its original scope. For behavior changes, include callers and failure paths. Focused checks support iteration; the hosted pull request checks are the final whole-branch validation, and focused checks do not waive the applicable review policy.

Before pushing, for Rust, manifest, toolchain or build changes, run `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, `git diff --check` and focused nextest filters for the changed behavior, its callers and failure paths. Do not run the full suite locally, with or without a signing key: on every pull request the hosted `CI` `tests` job runs nextest and the doctests with PostgreSQL and S3, and `Merge batch gate` runs them again on the combined source. Read the hosted checks on the pull request, matching each run's `headSha` to the PR head. Applicable reviews remain required. Worktrees on one machine may share one `CARGO_TARGET_DIR` to avoid compiling every dependency once per worktree; concurrent builds in those worktrees then wait on Cargo's lock on it. With a shared directory, `.agents/bound-target.sh` (run by `/implement`) cleans it for every worktree at once, including under a build already running, because `cargo clean` does not wait for one; raise `AGENTSCM_TARGET_LIMIT_GB` or run it only when no other worktree is building. A whole-branch gate that you run by hand may satisfy a later workflow step without rerunning it only when its exact source and test inputs, parent/candidate mapping, `Cargo.lock`, toolchain, feature flags, nextest version and configuration, and service environment remain applicable and unchanged. Retain the original commands and results, the tested snapshot and environment, and a comparison showing that the later candidate matches them; a workflow-step or command-invocation label alone is not evidence of reuse.

Any later change invalidates the evidence for affected checks. Rerun those checks; the head is ready when its hosted checks pass on it. A hand-run gate's result is reported as unsigned. Changes to the test runner or its configuration always require the full nextest suite, separate doctests and corresponding documentation checks even when the configuration diff is small; the hosted checks run all three on every pull request, nextest with the default profile.

## Heavy-job queue helper

The per-user local FIFO queue in `tools/heavy-job-queue.rs` serializes resource-intensive local checks alongside other queued work on one Unix computer. Kind labels do not change order. Sessions keep the `PATH` they started with, so put the required Node 24 toolchain first on `PATH` before running documentation or UI checks.

The standalone `tools/heavy-job-queue.rs` tests are outside Cargo and are not run by `cargo nextest`. After changing the helper, compile and run its process tests explicitly from the repository root:

```sh
rustfmt --edition 2024 --check tools/heavy-job-queue.rs
queue_tests=$(mktemp -d)
rustc --edition=2024 -D warnings --test tools/heavy-job-queue.rs -o "$queue_tests/tests"
"$queue_tests/tests"
rm -rf "$queue_tests"
```

The fourteen tests cover FIFO ordering, cancellation, status and argument boundaries, the waiter's report of what it waits on, stale waiters and legacy locks, a process table larger than queue files, supervisor death and process-group exclusion, blocked-head resource admission, a head whose checkout was removed leaving the queue, malformed, oversized or symlinked metadata, interrupted atomic metadata publication, cancellation during descendant drain, and status and registration while an escaped descendant retains the slot descriptor. They compile their own supervisor with the pinned `rustc` and need Unix shell tools, `ps` and Python 3; wrapper bootstrap additionally needs `shasum`. Qualification on macOS uses synthetic memory and disk probes with real processes and file locks. Linux runtime behavior remains unqualified; a cross-target compile establishes compilation only. These helper tests supplement the full-head gate and do not establish durability across power loss or support descendants that both escape the group and close the inherited descriptor.

## Compare coverage

Use one fixed source revision, Rust toolchain, nextest version, feature set and service environment. Retain the inventories from these commands:

```sh
cargo test --locked -- --list > cargo-test-list.txt
cargo nextest list --locked --run-ignored all --message-format oneline > nextest-list.txt
cargo test --locked --doc -- --list > doctest-list.txt
```

Record the discovered test counts, normalize names where the runners format them differently, and investigate every missing or additional entry. Compare the nextest inventory plus the separate doctest inventory with the ordinary Cargo inventory. Also record ignored tests and tests that return early because an external service variable is absent; discovery is not proof that a test body completed.

The default local gate does not execute ignored tests. PostgreSQL tests can return early unless `AGENTSCM_TEST_DATABASE_URL` is set, and S3 tests can return early unless the `AGENTSCM_TEST_S3_*` variables are set. Linux CI supplies both services. Ignored live-Docker tests remain a separate serial qualification surface and are not covered by the default nextest run.

## Measure build and execution

Measure on an otherwise idle host and record the exact revision, operating system, hardware, Rust toolchain, nextest version, service configuration and cache state. Build once, then time warm execution without deleting Cargo artifacts between commands:

```sh
/usr/bin/time -p cargo test --locked --no-run
/usr/bin/time -p cargo test --locked
/usr/bin/time -p cargo nextest run --locked
/usr/bin/time -p cargo test --locked --doc
```

Report build time separately from each warm execution time, along with test counts, failures, ignored tests, early returns and service availability. Do not claim an improvement from unmatched revisions or environments.

The suite is limited by summed test time, because every test slot is busy for most of a run, so a slow test costs wall time even while it only waits. To find where a slow test spends it, run the slowest tests one at a time (`cargo nextest run -j 1 --ignore-default-filter -E 'test(=NAME)'`) and compare each one's wall time with its CPU time (`/usr/bin/time -l` on the test binary, run with `--exact NAME`). CPU close to wall means compute, such as hashing the CLI, and CPU far below wall means waiting on a deadline, a lock or `fsync`. A Git wrapper that a lifecycle test runs thousands of times should be a `/bin/sh` script, not Python, because interpreter startup then dominates the test.

Two settings keep the slow cases short without weakening what they check:

- `[profile.dev.package."*"]` in `Cargo.toml` optimizes dependencies in dev and test builds (SHA-256 over the CLI, SQLite and the Hub's request handling) while the workspace crate stays unoptimized. The first build after the setting changes recompiles dependencies; the old unoptimized artifacts stay in the target directory until it is cleaned.
- `AGENTSCM_TEST_HEALTH_WAIT_SECS` and `AGENTSCM_TEST_CONTROL_TIMEOUT_SECS` replace the CLI's 60-second Hub health wait and 30-second `launchctl` deadline with a whole number of seconds. Only the quickstart tests that keep a Hub unhealthy or make `launchctl` hang set them; unset, the CLI keeps its production deadlines.

## Hosted checks and merge gate

**GitHub's checks are the merge gate.** What gates a merge is the hosted pull request checks and `Merge batch gate` in the merge queue. Every pull request to `main` runs the `CI` jobs `static` (formatting, the release-file checks and Clippy) and `tests` (the default-profile nextest suite and doctests with PostgreSQL and S3), `Dependency audit` (job `cargo-deny`, both `cargo deny` checks), `Workflow lint` (job `zizmor`), `Documentation site` (job `build`, the documentation build), `Windows` (job `check`, a `cargo check` of the Windows build) and `Conventional PR title`, plus `Installer` when its paths change. Queue admission reads `static`, `tests` and `Conventional PR title`, each by its newest run on the head (and refuses a trusted signed `agentscm/local-validation` failure if one is posted on the head; a missing, pending or error status does not block admission). So push, read all of those checks on the pull request, and queue it as soon as they are green and its one review is recorded; do not wait for anything else. Every merge batch runs formatting, Clippy, the default-profile nextest suite and the doctests again on the combined source, and `Merge batch gate` is the only required check on `main`. Do not merge `main` into a pull request branch unless GitHub reports a conflict, because the merge queue already tests against `main` and each merge reruns the hosted checks.

Org-managed signed local-validation attestations and reconciliation moved to [AgentSCM Hosted](hosted-vs-community.md); Community Edition retains [immutable local CI plans](advanced/local-ci-plans.md). On macOS, run the local checks directly for code that behaves differently on macOS, because hosted CI runs tests on Linux (its macOS release-target builds run nightly and on dispatch, build and Clippy only). Routine hosted jobs run on every pull request and by manual dispatch. An ordinary push to `main` runs `Container` to build and smoke-test the image. The `CI` release-target builds (musl and macOS) and the full `Windows` build and tests (job `windows`) run nightly on `main` and by manual dispatch, which release preparation dispatches on `main`. The trade-off is that breakage on those platforms can surface up to a day later and without a per-commit result, so a nightly failure may need bisecting. GitHub runs schedules on the default branch only, can delay or drop them under load, and disables them in a public repository after 60 days without repository activity. GitHub sends a scheduled-workflow failure notification only to the user who last changed the cron line, subject to that user's settings. There is no shared "main red" signal (that is [proposed](roadmap.md)), so check the run lists.

Hub container end-to-end runs only in the Release workflow, on the tagged commit before publication ([Hub release qualification](releasing.md#hub-release-qualification)), outside the routine PR gate. A green PR does not establish that these scenarios executed.

## Routine local checks

The four Rust commands at the top of this page run for any Rust, manifest, toolchain, build or embedded-asset change (such as `THIRD_PARTY_NOTICES.md`, `docs/assets/agentscm-icon.png` and `docs/openapi-work-insights.json`). A documentation-only change runs the documentation checks below. Missing tools fail a required command; they are never treated as a successful skip.

Install the pinned Rust toolchain, Git 2.45 or newer, nextest 0.9.148, cargo-deny 0.20.2, zizmor 1.21.0 and ShellCheck 0.11.0. Use Node 24 with npm for the local documentation and installer checks; Node 24.21.0 is the local qualification baseline. Hosted installer fallbacks retain Node 22, and documentation publishing uses its separately pinned Node version. Toolchain probes record versions but do not enforce these installation pins. For example:

```sh
cargo install cargo-deny --version 0.20.2 --locked
export AGENTSCM_CI_TOOLS="$(mktemp -d)"
python3 -m venv "$AGENTSCM_CI_TOOLS"
"$AGENTSCM_CI_TOOLS/bin/pip" install zizmor==1.21.0
export PATH="$AGENTSCM_CI_TOOLS/bin:$PATH"
```

Keep tool environments outside the tracked source or ignored locally; do not commit them. Install ShellCheck 0.11.0 through its official distribution or a package manager that supplies that version. PostgreSQL and S3 services are required for an accepted attestation under this repository's policy. The runner passes an allowlisted environment, so put the installed executables on `PATH` before invoking it. It is trusted-local execution, not a sandbox for unreviewed contributions.

| Group | Local commands and selection |
| --- | --- |
| Dependency audit | `cargo deny --all-features --config deny.toml check` for root manifest/lock/config changes; `cargo deny --manifest-path tools/portable-verifier/Cargo.toml --all-features --config deny.toml check` for the portable verifier. A deny configuration or toolchain change selects both. |
| Workflow security | `zizmor --offline --no-progress .github/workflows` for `.github/**` or zizmor configuration changes. Offline mode omits GitHub API-dependent audits and uploads no SARIF. |
| Installer | `shellcheck -s sh install.sh` for shell installer changes; `npm --prefix packages/npm test` for installer, package or release-installer changes. |
| Documentation | `npm --prefix docs-site ci --ignore-scripts`, then `npm --prefix docs-site audit --audit-level=low`, `npm --prefix docs-site run build` and `npm --prefix docs-site run check` for docs/site changes. |
| Release metadata | Rustfmt checks `tools/release-files.rs`; rustc builds and runs its tests and `--check` tool. Manifest, lockfile, helper, toolchain and release-workflow changes select this check. |

Individual commands can be run directly during local iteration; retain their actual results and omissions.

Run both dependency audit commands periodically even when no source changes select them: newly published advisories do not change the Git diff. There is no automatic weekly hosted audit. Audit results describe the advisory database at run time, not a continuously monitored guarantee.

### CodeQL repository setting

The local Rust Clippy gate, cargo-deny dependency audit and offline zizmor workflow lint are narrower checks than CodeQL. They do not provide equivalent multi-language or dataflow security analysis. CodeQL default setup is a GitHub repository setting, separate from tracked workflow files. Retiring it requires the maintainer to disable that setting and verify the readback; a merged documentation or workflow change alone does not disable it. With repository administration permission, inspect, disable or restore default setup using GitHub's [code-scanning API](https://docs.github.com/en/rest/code-scanning/code-scanning#update-a-code-scanning-default-setup-configuration):

```sh
gh api repos/agentscm/agentscm/code-scanning/default-setup
gh api --method PATCH repos/agentscm/agentscm/code-scanning/default-setup -f state=not-configured
gh api repos/agentscm/agentscm/code-scanning/default-setup
# Restore default setup when explicitly desired:
gh api --method PATCH repos/agentscm/agentscm/code-scanning/default-setup -f state=configured
```

Readback confirms configuration, not cancellation of already-running scans or measured runtime/cost savings. This change does not qualify private-repository billing or a replacement SAST engine.

## Resource audit boundaries

At the revision where nextest was introduced, the audit found temporary-directory isolation, ephemeral ports, random PostgreSQL schemas and process-local telemetry state. Those patterns support concurrent execution but do not prove every timing interaction is safe. A source and inventory audit found 109 PostgreSQL fixture tests across ten integration modules, which then ran in the serial `hub-postgres` group. That group was removed once each fixture test got its own database, so a PostgreSQL test's name no longer affects scheduling. The hosted-laptop tests retain a process mutex, and repeated RSA key generation may affect runtime; both need empirical observation during qualification. The S3 backend keeps its single-process nextest group because its existing bucket-creation mutex is process-local.

Nextest overlaps different test binaries, increasing peak filesystem and subprocess activity compared with Cargo's binary-at-a-time ordering. Qualification exposed two timing-sensitive fixtures. The Git descendant test launcher now avoids directly executing newly written scripts while retaining the tests' output/timeout limits and late-write assertions. The separate `Io` failure and primary-stop classification weakness remain under investigation in [issue 49](https://github.com/agentscm/agentscm/issues/49) and may recur. The checkpoint crash test now uses a small payload, pauses at a test-only post-commit durable-pending boundary, confirms readiness and SIGKILLs the child before recovery; a separate recovery test retains the 32 MiB case through manually staged rows. The crash test does not establish 32 MiB checkpoint staging under a crash or a kill during the middle of checkpoint finishing. Neither fixture receives an exclusive scheduler slot. The crash test and its subprocess helper moved from the `workspace` integration binary into `workspace::tests` in the library; account for those two name changes when comparing inventories across the adoption.

This nextest adoption covers the documented contributor gate and the Linux CI test job. Windows and execution-live workflows keep their existing runners because equivalent nextest behavior has not been qualified there. The CI `tests` job and the merge batch each split the suite into three shards (`--partition count:N/3`).

## Initial qualification observations

The initial comparison used identical Rust/test inputs at `5e586acea5eb3f547c4a170685f7ce24fcce0c25`, Rust 1.96.0 and nextest 0.9.148 on one shared macOS arm64 host with 14 logical CPUs. Cargo artifacts were warm after a separate 64.27-second build. These are single observations with host contention, not a general speedup claim or measurements of the later fixture corrections:

| Selection | Cargo | Nextest | Coverage and result |
| --- | --- | --- | --- |
| Full discovered suite | 771.20 s | 397.33 s | 1,884 discovered, 52 ignored; Cargo had 42 failures, nextest had none; service bodies could return early |
| Same 42 tests in five integration binaries | 28.71 s | 17.14 s | Both passed all 42; same source and configuration for this pair |

The table durations and the later 457.46-second result are command wall-clock measurements, not nextest's internal summary. The initial inventories matched every test and ignored flag. Separate doctests passed with zero cases. A later full nextest run exposed the two fixture failures described above; its 457.46-second result was not clean. Corrected fixtures passed 20 isolated output-limit repetitions and five checkpoint-crash repetitions before final whole-branch validation.

With local PostgreSQL and the CI-pinned S3 emulator enabled, the serial service groups eliminated the observed advisory-lock failures and all 14 S3 cases passed. The 247-case service selection finished with 246 passes and one PostgreSQL scale-test failure at its existing one-second assertion; that case passed focused controls under both Cargo and nextest. These outcomes do not establish universal timing stability. Subprocess primary-stop classification remains a separate [follow-up](https://github.com/agentscm/agentscm/issues/49). The hosted Linux Cargo baseline took 406 seconds in the test step; the corresponding nextest CI result must be assessed on the PR rather than inferred from the macOS observations.

## Merge batches

The default-profile merge-group gate is enforced: the default branch merges through GitHub's merge queue, so `gh pr merge` queues a PR and it lands only after `Merge batch gate` passes on the combined source. Selected PR evidence is never evidence for combined source. The release-only Hub qualification above is unchanged.
