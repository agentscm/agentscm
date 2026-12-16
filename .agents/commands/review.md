# Review Branch Changes

Review the current branch from its merge base with `origin/main`, then address every unambiguous valid finding. Invoking this command authorizes focused local fixes and commits, not pushing, opening a PR, merging, or enabling auto-merge.

## Reviewer independence

If this session wrote any of the change, delegate the review to a fresh read-only subagent (`strong` level). Pass the repository root, branch name, `git diff --stat origin/main...HEAD`, the review criteria below, and the requirement to read `README.md`, `CONTRIBUTING.md`, and `STYLE.md`. Verify every returned finding against the files before presenting it. If fresh delegation is unavailable, disclose that limitation.

Do **not** dump the reviewer's full prose or a "Positives" section — jump straight to the concise stats + fix-plan table below.

## Instructions

1. Read `README.md`, `CONTRIBUTING.md`, and `STYLE.md`.
2. Run `git fetch origin main` and compare against `origin/main` (never a stale local `main`):

   ```sh
   git log --oneline origin/main..HEAD
   git diff --stat origin/main...HEAD
   git diff origin/main...HEAD
   git status --short
   ```

3. Read every changed file with surrounding context, including tests, fixtures, docs, workflows, config, and agent instructions.
4. Review for:
   - correctness, regressions, edge cases, and deterministic behavior;
   - explicit treatment of failures, unsupported cases, and incomplete evidence (uncertain or interrupted outcomes recorded as unknown or blocked, never stale success);
   - separation between fixture, real-transport, and live-service evidence, and between build, code inspection, and runtime evidence;
   - isolation of untrusted inputs from credentials and trusted reporting logic;
   - bounded runtime, output, and resources;
   - Rust ownership, error propagation, panic safety, public API design, and narrow lint exceptions;
   - synthetic, reproducible tests for real observable behavior — flag and delete tautological unit tests where mocks dictate the outcome, assertions echo constants/constructors/call wiring, or source greps lock down internals;
   - docs matching implemented interfaces, behavior, and limits (`docs/roadmap.md` is edited only during release updates per `docs/releasing.md`; flag feature-branch edits to `docs/roadmap.md` and any row claiming proposed work as implemented);
   - dependency provenance, licenses, notices, confidential data, and machine-specific paths.
5. Run the [pre-push checks](../../AGENTS.md#pre-push-checks) for the changes under review.
6. Return a 1-line summary, finding stats, and severity-ranked real issues (`High` correctness/safety/security/data-loss, `Medium` maintainability/coverage, `Low` limited worth-fixing) with `path:line`, risk, and concrete fix. Skip praise and trivial style nits. Do not object to a closing reference solely because deployment, activation, or live qualification remains outstanding unless that is the issue's primary deliverable.

## Follow-up

Print a 1-line stats summary (`Review: N findings (X Fix, Y Skip, Z Ask)`) and a concise table:

| # | File | Issue | Action |
|---|---|---|---|
| 1 | `path/to/file.rs:42` | Brief description | Fix / Skip (why) / Ask |

Reserve **Ask** strictly for forks where two defensible choices produce materially different behavior or scope.

- **No `Ask` items:** apply every **Fix** immediately, add focused tests where a behavioral gap was exposed, rerun the pre-push checks, and commit via `/commit` (do not push unless requested).
- **With `Ask` items:** apply, validate, and commit unambiguous **Fix** items first, then ask only the open questions.
- Report the final disposition stats, check results, and residual testing or evidence gaps.
