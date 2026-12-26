<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/agentscm-logo-dark.png">
    <img src="docs/assets/agentscm-logo.png" alt="AgentSCM" width="270">
  </picture>
</h1>

**Stop your coding agents from redoing each other's work — and stop paying for it twice.**

Run two or more coding agents at once (tabs, worktrees, or a teammate's Codex next to your Claude
Code) and they quietly edit the same files, retry the same failed fix, and re-run the same cloud
tests. AgentSCM tells each agent what the others are doing *before* it edits, gives it a short map
of the code instead of a full re-read, and breaks retry loops early. It sits beside Git, GitHub and
GitLab: no migration, nothing written to your repository, and if AgentSCM is down your agents
carry on as normal.

Works with Claude Code, Codex, Cursor, GitHub Copilot, Gemini CLI, Antigravity, Grok Build,
Factory Droid, Qwen Code, Junie CLI, Crush, Windsurf, Cline, Roo Code, OpenCode, Amp and more
([full list](docs/agents.md)).

[Website](https://agentscm.ai) · [Install](docs/install.md) · [Supported agents](docs/agents.md) ·
Documentation · [Releases](https://github.com/agentscm/agentscm/releases)

[![npm downloads per week](https://img.shields.io/npm/dw/agentscm?label=npm)](https://npm-stat.com/charts.html?package=agentscm) [![npm downloads per month](https://img.shields.io/npm/dm/agentscm?label=npm)](https://npm-stat.com/charts.html?package=agentscm) [![latest release](https://img.shields.io/github/v/release/agentscm/agentscm?label=release)](https://github.com/agentscm/agentscm/releases/latest)

## Check your repository

When several agents share a repository, check for overlapping edits and repeated repairs.
The impact depends on the work, the number of concurrent sessions and how your tools are billed.

Estimate it on your own repository, offline (in releases after 0.18.0): `agentscm collisions --history 90 --estimate`
repeats your past merge commits with Git, prices only merges that conflicted between different people, and shows
each figure as Measured, Modeled or Assumed, with its sum. It claims nothing where it finds no such conflict,
including on squash-merge history. See how the estimate works.

Your own numbers: `agentscm client status` shows the savings AgentSCM recorded on your computer,
each labelled as an estimate.

## Get started in one minute

**Easiest: let your agent install it.** Paste this into Claude Code, Codex, Cursor or any coding
agent:

```text wrap
Install the latest AgentSCM release on this computer by following the "Let your coding agent set it up" steps at https://github.com/agentscm/agentscm/blob/main/docs/install.md#let-your-coding-agent-set-it-up exactly. Stop and show me the output if any step fails, and ask me whenever a browser step needs me.
```

**Or run it yourself** (macOS or Linux; needs `curl` and Git, no Node.js):

```sh
curl -fsSL https://agentscm.ai/install.sh | sh
```

This installs the latest verified release into `~/.agentscm/bin`, connects to AgentSCM Hosted Hub
(`https://app.agentscm.ai`) by default, signs you in (`agentscm login`) and connects **every coding
agent it finds**. On Windows, run `npx agentscm` in PowerShell (Node.js 18+; see
[Windows support](docs/install.md#windows)). Joining a self-hosted Hub instead? Add
`--hub-url https://hub.example.com` (or set `AGENTSCM_HUB`).

Then fully quit and reopen your agents, open a repository and ask one:

> Get started with AgentSCM.

**Just looking?** `npx agentscm demo` runs three scripted agents against a throwaway local Hub
and opens the page below. No account, Docker or repository changes.

**Check your repo right now:** `npx agentscm collisions --worktrees` lists which open
branches and worktrees touch the same files and which would conflict. Read-only, local, about
ten seconds.

## See what your agents are doing

The Community Edition serves one read-only page on your computer, **AgentSCM on this computer**
(`agentscm hub page --repo OWNER/NAME --login you` prints its link; see
the local page). It updates on its own.

**Now: every live task, and who shares which file.** Each row is one task: the agent working on it,
how long it has been active, its next step, the files it holds and the tokens it reported. The
orange line ties together agents in the same file (here three agents in `cart.ts`, each told
before editing). The dark card at the top is the latest catch: Cursor was already changing
`cart.ts`, Codex reached for it, and AgentSCM told Codex first, with Cursor's task and latest note.

![AgentSCM on this computer, Now tab: one row per task with its agent, state, next step, files and reported tokens; an orange line joins three agents working in cart.ts.](docs/images/local-page-now.png)

**Tamed: what AgentSCM stepped in on, and what that saved, with the sum shown.** The time saved is
a deliberately low guess with its calculation printed underneath (heads-ups × 2 min + pickups ×
5 min). Below it: how much of your agents' reported tokens went to repairing work already written,
failed attempts, reopened tasks, what agents did after a heads-up, and where the time went
(active, paused, blocked).

![AgentSCM on this computer, Tamed tab: 4 times AgentSCM stepped in and 11 minutes saved at a low guess, the sum shown; rework measured as 5% of reported tokens spent on repair; a bar of building, review, testing and repair tokens.](docs/images/local-page-tamed.png)

**Activity: the record behind every task.** Filter by state, agent or file. Each task shows its
timeline (started, told that Cursor and Claude Code were in the same file before editing), and
opens to who worked on it, the files it held and which other tasks touched them, and the branch it
lands on.

![AgentSCM on this computer, Activity tab: a task timeline with "Told that Cursor is in the same file, before editing it", and a task detail with active time, sessions, held files and the branch.](docs/images/local-page-activity.png)

Want a full web app for a team, with sign-in, Slack and history across computers? See
[AgentSCM Hosted](https://agentscm.ai).

Check this computer's connection and agent setup at any time:

```sh
agentscm client status --check
agentscm client doctor
```

In Codex, run `/hooks` once and trust the AgentSCM hooks. Other clients may ask you to trust the
folder or enable MCP. Installation does not mean every integration has been qualified in live
sessions; see [agent support and qualification](docs/agents.md#support-tiers).

> **Community Edition (public beta, `0.x`).** No repository migration; the default setup writes
> nothing to your repos, and hooks fail open if the Hub is unreachable. Hub database migrations
> run automatically on startup (back up before upgrading; downgrades are not supported). CLI flags
> and HTTP APIs may change between `0.x` releases, and you own scale and security qualification
> for self-hosted deployments. Git and your forge keep merge authority.

See [install options](docs/install.md) for platform requirements, `--only`, `--dry-run`,
build provenance verification, and uninstall (`agentscm uninstall`). Public release binaries
connect to [AgentSCM Hosted](https://app.agentscm.ai) by default (or another Hub via `--hub-url`
or `AGENTSCM_HUB`).

## What you can do

| Need | Available capability | Start here |
|---|---|---|
| Continue during a forge disconnection | Private task context, local command receipts, saved PR/MR drafts and explicit read-only GitHub/GitLab revalidation | Continuity preparation |
| Catch up before taking over | Durable work claims, checkpoints, blockers, handovers and bounded agent briefings | Stand-up and catch-up |
| Coordinate concurrent edits | Shared file intents, overlap notices and handoff requests across machines; read-only Git branch/worktree collision checks | Coordination · Collision checks |
| Inspect what an agent changed and checked | Source-bound action records with separate outcome, coverage, freshness and evidence availability | Change capture |
| Connect code and context | Read-only committed Git files, history and diffs beside available local conversations and recorded actions | Repository explorer · [Open this computer](docs/connect-this-computer.md) |
| Make a team's PR process visible | Experimental `pr-gate` v1: adopted steps, head-bound evidence, findings and next actions; opt-in Claude Code/Codex Stop hooks | Supported skills |
| Continue a managed task with another agent | Experimental local Claude Code/Codex continuation of enrolled Work, with bounded source edits, artifacts and retained context | Portable responsibility |
| Run reviewed team rules | Experimental owner-reviewed contracts, rehearsal and guarded post-merge artifact workflows | Operating policy |
| Retain an owner's commitment | Living Promises keep versioned requests, criteria and constraints; agent proposals and reports remain advisory | Living Promises |
| Pilot controlled native landing | Immutable revisions, pinned checks, bounded Claude Code review and human approval checked at native admission | Native workflow loop |

Coordination is **not locking**. Live and stale holds never refuse an edit: supported pre-edit
hooks let the edit through with a one-time note carrying the holder's task, branch and latest
checkpoint, tell the holder once on its next call, and handled Hub outages or hook timeouts let
edits through
(Copilot CLI command hooks fail closed on a missing command, crash or other non-timeout non-zero
exit; see [Hooks fail open](docs/agents.md#hooks-fail-open)). Cursor is currently wired for
post-edit notes; MCP-only clients receive advice. Shell writes are not checked
beforehand; Claude Code and Codex hooks report which files a shell call changed only after it
ran. Only announced work is visible, and
same-file overlap is not proof of conflict. See [support boundaries](docs/agents.md).

`pr-gate` evidence is **self-reported**. A recorded test, independent review or approval is
not proof that it happened. Its opt-in Stop hook gates session completion; it does not own
GitHub merge permissions or replace branch protection.

## Source and evidence you can inspect

Change capture retains bounded session facts and can bind an observed command to the source,
recipe and setup recorded before it ran. Clean Git bindings identify commits and trees;
working-file capture handles dirty source and reports omissions. Outcome, evidence availability,
coverage, source drift and freshness stay separate. A local receipt remains a caller assertion,
not independently verified execution.

Claude Code and Codex capture visible prompts, assistant replies and supported tool records
from their native session files as well as hooks. When one parent chat explicitly starts Work in
several repositories, its visible history follows each Work, including earlier context. Each
repository's sharing setting and the author's opt-out still apply. Hidden reasoning and system
instructions are excluded. Capture is bounded and best effort; missing events and unavailable
evidence remain visible. Cursor, Copilot and Gemini CLI capture the visible fields their hooks
provide, with no history-file replay. Cursor and Gemini supply replies and model metadata;
Copilot does not. Automatic token usage is available for Claude Code and Codex. See
capture and qualification.

Manually configured capture defaults to **metadata-only**, retaining no conversation bodies.
Connected checkouts that follow the Hub use its repository sharing setting; new Hubs enable
sharing by default. Each author can opt out, and a checkout can be pinned to local capture.
Shared bodies are redacted on the computer on a best-effort basis, then uploaded. While the
repository shares agent conversations, anyone who can read the repository on the Hub can read
them; otherwise only the person sharing them and Hub admins can. Hub retention defaults to 30 days.
Turning sharing off stops future sharing; existing copies remain until expiry or deletion.
Read sharing, access and deletion
before enabling it. This is distinct from task text and coordination metadata the Hub already
stores; see Hub data.

The optional repository explorer API reads local source and retained evidence. It does not run an
agent, execute checks, fetch or check out branches. Native CLI source and workflow tools remain
available.

## Git, forge checks and native workflows

Keep using your existing Git merge path. Experimental bridges can capture clean commits,
reconcile changes, export native source and publish a separate candidate branch with a GitHub
PR or GitLab MR. These bridges have synthetic/fake-provider qualification; live forge and
attached SSH operation are not qualified. See Git exchange.

In the optional native workflow, checks and review apply to an immutable revision. Fixes create
new source that needs fresh qualifying evidence. Required evidence, current context, policy,
target and human approval are checked at native landing. Approval and landing are separate
operations. See the workflow guide and the
single-server Community workspace pilot.

The opt-in GitHub workflow status also handles a restricted **merge-group** case: Unix,
GitHub App connections, and a single candidate whose group source matches its qualified native
source. Combined/stacked group source is unsupported. This path is fake-tested only and has not
been live-qualified; do not require it on a queue-protected branch before qualification.
See GitHub merge queues.

AgentSCM does not configure branch protection or grant forge merge authority. An old green run,
a session report or an advisory status cannot authorize different source. Git remains authoritative.

## Operating a self-hosted Hub

- **You run the Hub.** Shared data goes to the service you configure. Review its
  data handling and deployment guide.
- **Native execution is a trusted-team pilot.** It needs persistent storage and explicit
  recovery; automatic failover and production security/scale qualification are not provided.
- **Back up native state separately.** Git exports preserve source, not workflow or approval
  state. Follow the backup and recovery guide.
- **Telemetry requires configuration.** No usage event can be sent until an endpoint and
  data-handling profile are configured. See [data and controls](docs/telemetry.md).

## Documentation and contributing

Documentation index · [CLI reference](docs/reference/cli.md) ·
Architecture · Current capabilities · [Changelog](CHANGELOG.md)

These docs describe the release tag or branch you are viewing. See
[SECURITY](SECURITY.md) and the [Code of Conduct](CODE_OF_CONDUCT.md) for reporting and conduct
guidelines.
For setup help or hosted Hub questions: support@agentscm.ai.

AgentSCM is **source-available under FSL-1.1-ALv2**; see [LICENSE](LICENSE).
AgentSCM and Counterbranch are trademarks of DUVATL, Inc.; see [TRADEMARKS](TRADEMARKS.md).
Other product names describe compatibility and belong to their respective owners.
