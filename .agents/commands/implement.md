# Implement an Issue

Take a GitHub issue to a reviewed, open pull request, stopping where its tier says. `$ARGUMENTS` must name an issue: a number, `#number` or URL. If not, ask for one and stop.

Invoking this command authorizes a feature branch, edits, local checks, commits, pushing that branch and opening its pull request. That is the approval `/pr` needs. It does not authorize merging or auto-merge; `AGENTS.md` says who merges.

## 1. Read the issue

1. If `.agents/prune-worktrees.sh` and `.agents/bound-target.sh` exist, run them first to reclaim disk from finished work. Report what they removed in one line, and continue if they fail.
2. `gh issue view <issue> --json number,title,body,labels,comments,state,closedByPullRequestsReferences`. Stop if it is closed or already has a closing pull request. Read the exact issues, pull requests or commits it cites, not loose search matches.
3. Read `AGENTS.md`, `README.md` and the README of each area the issue names.

## 2. Reconnaissance

Give one fresh read-only subagent (`frontier` level) the issue text, the repository root and this brief:

> Do not edit files. Open every file a claim rests on, recount any number the issue gives, and mark what you could not verify. Answer in order: (1) Does this change need to exist, or does something already do it? (2) Is there a concept to reuse — an existing type, table, command, skill, config key or doc section that already means this and could be extended? (3) Only then, the closest pattern to mirror. Return: the concept to reuse (or "none" and why); files to change with `path:line`; what the change makes obsolete and should delete; 1–3 testable, committable phases; tests to add or change (real behavioral seams only — never tautological mock-echo, constant-echo or source-grep tests); estimated changed lines outside tests, lockfiles and generated snapshots; anything new or sensitive per `AGENTS.md`; questions the issue does not settle; checks an agent can run vs checks only a person can.

Spot-check its key claims yourself. If it finds nothing to implement, stop and say what the issue needs.

## 3. Propose a tier and stop where it says

Size the change with `AGENTS.md`'s tier table (highest matching rule wins). Report the proposed tier, line estimate and each new or sensitive item next to the issue's tier.

- **At or below the issue's tier** (`tier-*` label or text): continue. An L change also needs a plan one maintainer approved in the issue; if one approves it in this session, post the plan on the issue noting who approved, otherwise post it and stop until approved. Another maintainer reviews it later without blocking work.
- **No tier on the issue**: S continues; for M or L, comment the proposal on the issue and stop.
- **Above the issue's tier**: stop and ask (split, move up a tier, or drop).
- If a step 2 question changes behavior, scope or a trust boundary, ask before writing code with 2–3 options and a recommendation. Settle naming and file placement from repository patterns without asking.

## 4. Branch and claim

1. `git status --porcelain` must be empty. Never stash or discard someone's work. Run `git fetch origin main`.
2. On a feature branch for this issue, continue there; on an unrelated one, stop. From `main`, create `<type>/<number>-<slug>` from `origin/main` (`fix`, `feat`, `refactor`, `docs` or `chore`).
3. Call `agentscm_start` with your session's title as `task`, the step 2 files as `paths` and the branch as `branch`.

## 5. Implement

Run phases sequentially (subagents share the working tree). Do each phase yourself or delegate to a fresh subagent (`standard` level; retry a failed phase on `strong`) with the repository root, branch, target behavior, this phase only, file anchors, concept to reuse and tests to write. Write real behavioral tests first where there is a seam — never tautological unit tests where mocks dictate the outcome, assertions echo constants or call wiring, or source greps lock down internals and slow down change (delete any you touch). Commit each phase via `/commit`, then check `HEAD` moved, the diff matches the phase and the tree is clean.

Recount changed lines after each phase. If the change passes its tier limit or hits something new or sensitive, stop and ask (split, move up a tier, or drop).

Run the checks `AGENTS.md` and `README.md` give for each changed area plus `git diff --check`. A check failing three times, or for a reason outside the change, is a stop. Report skipped tests as coverage limits, never as passes.

## 6. Review

Run `/review` on `HEAD`, then handle its findings as it says.

## 7. Pull request

Follow `/pr` to push, open the pull request and read hosted checks. Stay with it through checks and merge per `AGENTS.md`, then call `agentscm_done` with `outcome` `complete`. If you stop first, checkpoint a pause naming the pull request and what it waits on.

Final report: tier and why, commits, review stats (`N findings: X fixed, Y skipped, Z asked`) plus noteworthy catches only (no verbatim review dump or "Positives" section), checks run and results, and what was not verified (keeping fixture, local-service and live evidence apart).
