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

**Check your repo right now:** `npx agentscm collisions --worktrees` lists which open
branches and worktrees touch the same files and which would conflict. Read-only, local, about
ten seconds.

## See what your agents are doing

[AgentSCM Hosted](https://app.agentscm.ai) provides your team's live web view across computers and
agents: every active task and who shares which file, overlap notices delivered before conflicting
edits happen, estimated time and token savings, and the activity timeline behind each branch and PR.

Check this computer's connection and agent setup at any time:

```sh
agentscm client status --check
agentscm client doctor
```

In Codex, run `/hooks` once and trust the AgentSCM hooks. Other clients may ask you to trust the
folder or enable MCP. Installation does not mean every integration has been qualified in live
sessions; see [agent support and qualification](docs/agents.md#support-tiers).

> **Public beta (`0.x`).** No repository migration; the default setup writes nothing to your repos,
> and hooks fail open if the Hub is unreachable. CLI flags and HTTP APIs may change between `0.x`
> releases. Git and your forge keep merge authority.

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
| Make a team's PR process visible | Experimental `pr-gate` v1: adopted steps, head-bound evidence, findings and next actions; Claude Code/Codex/Cursor Stop hooks | Supported skills |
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
not proof that it happened. Its workflow Stop hook gates session completion; it does not own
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

## Telemetry and data handling

- **Telemetry is off by default.** No usage event can be sent unless an endpoint and
  data-handling profile are configured and opted into. See [data and controls](docs/telemetry.md).

## Documentation

Documentation index · [CLI reference](docs/reference/cli.md) ·
Architecture · Current capabilities · [Changelog](CHANGELOG.md)

These docs describe the release tag or branch you are viewing. See
[SECURITY](SECURITY.md) and the [Code of Conduct](CODE_OF_CONDUCT.md) for reporting and conduct
guidelines.
For setup help or hosted Hub questions: support@agentscm.ai.

See [LICENSE](LICENSE) for binary and distribution license terms.
AgentSCM and Counterbranch are trademarks of DUVATL, Inc.; see [TRADEMARKS](TRADEMARKS.md).
Other product names describe compatibility and belong to their respective owners.
