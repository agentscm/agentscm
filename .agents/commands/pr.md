# Create Pull Request

Prepare and create a pull request for the current branch. Invoking `/pr` is explicit approval to create the pull request; it does not authorize merging or enabling auto-merge.

## Instructions

1. Read `README.md`, `CONTRIBUTING.md`, `STYLE.md`, and `.github/pull_request_template.md`.
2. Run `git fetch origin main`, identify the current branch, and stop if it is `main` or detached.
3. Inspect the scope with `git log --oneline origin/main..HEAD`, `git diff --stat origin/main...HEAD`, `git diff origin/main...HEAD`, and `git status --short`. Stop if there are uncommitted changes or no branch commits.
4. If `origin/main` advanced after divergence, report it. Do not rebase, merge, or force-push automatically; merge `main` only when GitHub reports a conflict (the merge queue tests against `main`).
5. Run the [pre-push checks](../../AGENTS.md#pre-push-checks) for the whole branch. Stop if a check fails; keep missing prerequisites and unverified behavior explicit.
6. Link related issues only from reliable evidence (branch name, commits, issue/PR links), never loose title matches.
7. Use `$ARGUMENTS` as the title if supplied and compliant; otherwise write a factual Conventional title under 72 characters matching recent commit style.
8. Draft the body from `.github/pull_request_template.md`:
   - **What and why**: observable behavior and why it changed.
   - **How it was tested**: exact commands, results, and what did not run (note hosted checks as remaining validation).
   - **Limits**: known gaps, unsupported cases, unobtained evidence, and follow-ups.
   - **Roadmap**: one `Roadmap:` line per affected `docs/roadmap.md` row (row and new status), or `Roadmap: none`. Unless this is a release roadmap update (`docs/releasing.md`), restore any `docs/roadmap.md` edit from `main` in a new commit and carry the note here instead.
   - **AI assistance**: check the applicable option, name the tool, and state what the author verified.
   - **Checklist**: retain and check only verified items.
   - Add `Closes #<issue>` when requested behavior is implemented and automated tests pass (deployment, activation, operator config, and unavailable live qualification alone do not block closure unless they are the primary deliverable).

   Keep fixture, real-transport, and live-service evidence distinct. Never equate exit code zero with qualified behavior, and never add generated-by footers, `Co-authored-by` trailers for tools, vendor branding, session links, promotional text, or false human-only claims.
9. Push with `git push -u origin <branch>` (never force-push) and verify the remote SHA matches `HEAD`.
10. If an open PR already exists for the branch, report its URL. Otherwise create it:

    ```sh
    gh pr create --base main --assignee @me --title "<title>" --body-file <temporary-file>
    ```

11. Read hosted checks with `gh pr checks <PR#>`. Merge gates are: `CI` (`static` and `tests` with PostgreSQL and S3), `Dependency audit` (`cargo-deny`), `Workflow lint` (`zizmor`), `Documentation site` (`build`), `Conventional PR title`, `Installer` when its paths change, and `Merge batch gate` in the merge queue.
    - `/pr` does not authorize code changes on failure: report the failure and leave the head not ready.
    - A failure proven unrelated to the change (e.g. same test failing on `origin/main` or untouched code) may be rerun on the same head (`gh run rerun <run-id> --failed`); report that you did and which test failed. Never call a failure a flake without evidence.
    - Once hosted checks are green and one review is recorded, it is ready to queue (merge only where `AGENTS.md` allows; `/pr` does not authorize merging).
    - Signed local attestation (`tools/attest-pr.sh <PR#>`) is optional: run it only on release candidates or macOS-specific changes (in the background; never post commit statuses yourself).
12. Report the PR URL, title, head SHA, local and hosted check results, and limitations. Do not merge or enable auto-merge.
