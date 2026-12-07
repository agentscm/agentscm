# Commit Changes

Commit intended working-tree changes with a factual message. If `$ARGUMENTS` supplies a message, use it after checking it against repository writing rules.

## Instructions

1. Read `README.md`, `CONTRIBUTING.md`, and `STYLE.md`.
2. Run `git fetch origin main`, `git branch --show-current`, `git status --short`, `git diff --stat`, and `git diff --staged --stat`.
3. Never commit on `main`. If on `main`, create a focused feature branch. If on an unrelated or already-merged branch, stop and ask rather than moving commits or stashing changes.
4. Check `git log HEAD..origin/main --oneline`. If upstream advanced, report it; do not rebase, and merge `main` only when GitHub reports a conflict.
5. Stage only the intended paths (never `git add -A` without verifying every changed and untracked path belongs to this commit). Re-read `git diff --staged` to confirm no credentials, confidential data, machine-specific paths, unrelated edits, or accidental generated files.
6. Run the [pre-push checks](../../AGENTS.md#pre-push-checks) for staged changes plus `git diff --cached --check`. Stop if a required check fails or cannot run; report skipped tests explicitly. Runner or test-configuration changes still require full nextest and doctests (run by hosted checks on every PR).
7. Write a concise subject under 72 characters (prefer conventional prefixes `feat:`, `fix:`, `docs:`, `test:`, `refactor:`, `chore:`); add a body only when reason or material limits are not clear from the subject. Optional `Assisted-by: <tool or model>` trailer; never include `Co-authored-by` for tools, vendor branding, generated-by footers, session links, or false human-only claims.
8. Commit without `--no-verify`. Do not push.
9. Report commit hash, subject, committed paths, checks run, and limitations.
