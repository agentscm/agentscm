<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/agentscm-logo-dark.png">
    <img src="docs/assets/agentscm-logo.png" alt="AgentSCM" width="270">
  </picture>
</h1>

**Catch Git rework and merge conflicts across parallel coding agents.**

AgentSCM gives developers and coding agents (Claude Code, Codex, Cursor, GitHub Copilot, and MCP
clients) advisory overlap warnings (pre-edit where hooks support it), branch and worktree collision
checks, and a shared view of who is working on what—alongside **your existing Git repositories and
GitHub or GitLab workflow**.

A self-hosted Hub holds coordination and shared records. Your computer can connect local
source and saved agent conversations to that view. Experimental native workflows add
revision-bound checks, review and explicit human approval; adopting coordination does
not require migrating your repository.

> **Community Edition (public beta, `0.x`).** AgentSCM runs alongside your existing Git repositories
> and forge with no repository migration (default quickstart writes nothing to your repos); hooks
> fail open if the Hub is unreachable, and Hub database schema migrations run automatically on
> startup (back up before upgrading; downgrades are not supported). CLI flags and HTTP APIs may
> evolve between `0.x` releases, and you own scale and security qualification for self-hosted
> deployments. Git and your forge retain merge authority.

[Website](https://agentscm.ai) · [Install](docs/install.md) · [Supported agents](docs/agents.md) ·
[Documentation](docs/README.md) · [Releases](https://github.com/agentscm/agentscm/releases)

[![npm downloads per week](https://img.shields.io/npm/dw/agentscm?label=npm)](https://npm-stat.com/charts.html?package=agentscm) [![npm downloads per month](https://img.shields.io/npm/dm/agentscm?label=npm)](https://npm-stat.com/charts.html?package=agentscm) [![npm downloads in the last 18 months](https://img.shields.io/npm/d18m/agentscm?label=npm%2018mo)](https://npm-stat.com/charts.html?package=agentscm)

## Quickstart

### See it in action

```sh
npx agentscm demo
```

With Node.js 18+ this needs no install. Without Node, `curl -fsSL https://agentscm.ai/install.sh | sh -s -- demo`
installs the binary and runs the same demo.

It starts a temporary local Hub, simulates three agents through its real hook endpoint, prints the
results in your terminal and opens the Hub's [local page](docs/local-page.md) to show their tasks,
shared files and decisions. Inside a Git repository it uses your file names; anywhere else, sample
ones. No account, Docker or forge is required; nothing is written to your repository. The agents
and decisions are scripted. Its output starts like this:

```text
1. demo-alex (claude-code) starts "Refactor error handling in a.txt" and edits a.txt and b.txt.
2. demo-riley (codex) starts "Add tests for c.rs" and edits src/c.rs; no conflict.
3. demo-sam (claude-code) starts "Update docs for a.txt" and edits a.txt. The hub lets it through with a one-time note.
4. demo-sam edits the same file again. Already noted: silent, let through.
5. demo-riley (codex) asks demo-alex's agent to hand over b.txt (experimental), and demo-alex hands it over; demo-riley's edit passes.
Hook latency: 3.0 ms median (1.8-12.0 ms over 9 calls); hub counted 0 refused, 0 repeated, p95 10 ms
```

Press Ctrl-C to stop. `--no-open` prints the page's link without opening a browser. The
[demo guide](docs/scripted-demo.md) covers prerequisites and limits.

### Connect your agents

On macOS or Linux, run once per computer, not once per repository. It needs `curl` and Git; no
Node.js. On Windows, use `npx agentscm` in PowerShell (Node.js 18+); see
[Windows support](docs/install.md#windows) for its current limits:

```sh
curl -fsSL https://agentscm.ai/install.sh | sh
```

This installs a verified release binary into `~/.agentscm/bin`, guides local Hub setup, signs you in and sets up **every detected
agent**: hooks for Claude Code, Codex, Cursor, GitHub Copilot, Gemini CLI, Factory Droid, Qwen Code,
Junie CLI, Crush, Grok Build's terminal app and Antigravity, and MCP for Windsurf, Cline, Roo Code,
OpenCode, Amp, Orca and T3 Code. A managed Hub runs natively
on Apple Silicon macOS; Linux and Intel macOS need Docker or an existing Hub. Setup writes no
repository files. The local Hub's first run opens a page to create and install its GitHub App.

To join a Hub that already runs:

```sh
curl -fsSL https://agentscm.ai/install.sh | sh -s -- --hub-url https://hub.example.com
```

Or let your coding agent do it: copy the prompt from
[Let your coding agent set it up](docs/install.md#let-your-coding-agent-set-it-up).

Then fully quit and reopen your agents. In a repository, ask one:

> Get started with AgentSCM.

In Codex, run `/hooks` once and trust the AgentSCM hooks. Other clients may ask you to trust
the folder or enable MCP. Installation does not mean every integration has been qualified in
live sessions; see [agent support and qualification](docs/agents.md#support-tiers).

Check this computer's connection and agent setup:

```sh
agentscm client status --check
agentscm client doctor
```

The self-hosted engine ships one read-only page, [AgentSCM on this computer](docs/local-page.md), and no other web interface; the CLI retains setup, sharing controls,
sign-out, diagnostics and recovery (see [this computer](docs/connect-this-computer.md)). For a
managed Hub with a web UI, see [AgentSCM Hosted](https://agentscm.ai).

A Hub on your own computer also serves a read-only page at `/local/`. Run `agentscm hub page --repo
OWNER/NAME --login you` for the link; see [the local page](docs/local-page.md).

![AgentSCM on this computer, the Now tab: one lane per task with its agent, state, latest note and files.](docs/images/local-page-now.png)

See [install options](docs/install.md) for platform/runtime requirements, `--only`, `--dry-run`,
containers and uninstall (`agentscm uninstall`). A managed native Hub is qualified on Apple
Silicon macOS; Docker is an explicit fallback. Self-hosted server deployment is
[agent-guided](docs/hosted.md).

## What you can do

| Need | Available capability | Start here |
|---|---|---|
| Continue during a forge disconnection | Private task context, local command receipts, saved PR/MR drafts and explicit read-only GitHub/GitLab revalidation | [Continuity preparation](docs/continuity.md) |
| Catch up before taking over | Durable work claims, checkpoints, blockers, handovers and bounded agent briefings | [Stand-up and catch-up](docs/standup.md) |
| Coordinate concurrent edits | Shared file intents, overlap notices and handoff requests across machines; read-only Git branch/worktree collision checks | [Coordination](docs/intents.md) · [Collision checks](docs/collisions.md) |
| Inspect what an agent changed and checked | Source-bound action records with separate outcome, coverage, freshness and evidence availability | [Change capture](docs/change-capture.md) |
| Connect code and context | Read-only committed Git files, history and diffs beside available local conversations and recorded actions | [Repository explorer](docs/repository-explorer.md) · [Open this computer](docs/connect-this-computer.md) |
| Make a team's PR process visible | Experimental `pr-gate` v1: adopted steps, head-bound evidence, findings and next actions; opt-in Claude Code/Codex Stop hooks | [Supported skills](docs/design/supported-skills.md) |
| Continue a managed task with another agent | Experimental local Claude Code/Codex continuation of enrolled Work, with bounded source edits, artifacts and retained context | [Portable responsibility](docs/advanced/portable-responsibility.md) |
| Run reviewed team rules | Experimental owner-reviewed contracts, rehearsal and guarded post-merge artifact workflows | [Operating policy](docs/advanced/operating-policy.md) |
| Retain an owner's commitment | Living Promises keep versioned requests, criteria and constraints; agent proposals and reports remain advisory | [Living Promises](docs/advanced/living-promises.md) |
| Pilot controlled native landing | Immutable revisions, pinned checks, bounded Claude Code review and human approval checked at native admission | [Native workflow loop](docs/advanced/claude-code-workflows.md) |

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
[capture and qualification](docs/change-capture.md).

Manually configured capture defaults to **metadata-only**, retaining no conversation bodies.
Connected checkouts that follow the Hub use its repository sharing setting; new Hubs enable
sharing by default. Each author can opt out, and a checkout can be pinned to local capture.
Shared bodies are redacted on the computer on a best-effort basis, then uploaded. While the
repository shares agent conversations, anyone who can read the repository on the Hub can read
them; otherwise only the person sharing them and Hub admins can. Hub retention defaults to 30 days.
Turning sharing off stops future sharing; existing copies remain until expiry or deletion.
Read [sharing, access and deletion](docs/change-capture.md#sharing-conversations-with-the-hub)
before enabling it. This is distinct from task text and coordination metadata the Hub already
stores; see [Hub data](docs/hub.md#data-the-hub-stores).

The optional repository explorer API reads local source and retained evidence. It does not run an
agent, execute checks, fetch or check out branches. Native CLI source and workflow tools remain
available.

## Git, forge checks and native workflows

Keep using your existing Git merge path. Experimental bridges can capture clean commits,
reconcile changes, export native source and publish a separate candidate branch with a GitHub
PR or GitLab MR. These bridges have synthetic/fake-provider qualification; live forge and
attached SSH operation are not qualified. See [Git exchange](docs/advanced/git-remote-network.md).

In the optional native workflow, checks and review apply to an immutable revision. Fixes create
new source that needs fresh qualifying evidence. Required evidence, current context, policy,
target and human approval are checked at native landing. Approval and landing are separate
operations. See the [workflow guide](docs/advanced/claude-code-workflows.md) and the
[single-server Community workspace pilot](docs/advanced/community-workspace.md).

The opt-in GitHub workflow status also handles a restricted **merge-group** case: Unix,
GitHub App connections, and a single candidate whose group source matches its qualified native
source. Combined/stacked group source is unsupported. This path is fake-tested only and has not
been live-qualified; do not require it on a queue-protected branch before qualification.
See [GitHub merge queues](docs/advanced/github-merge-queue.md).

AgentSCM does not configure branch protection or grant forge merge authority. An old green run,
a session report or an advisory status cannot authorize different source. Moving authority from
Git to the native ledger remains a separate proposed cutover, described in the [roadmap](docs/roadmap.md).

## Operating a self-hosted Hub

- **You run the Hub.** Shared data goes to the service you configure. Review its
  [data handling](docs/hub.md#data-the-hub-stores) and [deployment guide](docs/deployment.md).
- **Native execution is a trusted-team pilot.** It needs persistent storage and explicit
  recovery; automatic failover and production security/scale qualification are not provided.
- **Back up native state separately.** Git exports preserve source, not workflow or approval
  state. Follow the [backup and recovery guide](docs/advanced/community-workspace.md#operations-and-recovery).
- **Telemetry requires configuration.** No usage event can be sent until an endpoint and
  data-handling profile are configured. See [data and controls](docs/telemetry.md).

## Documentation and contributing

[Documentation index](docs/README.md) · [CLI reference](docs/reference/cli.md) ·
[Architecture](docs/architecture.md) · [Roadmap](docs/roadmap.md) · [Changelog](CHANGELOG.md)

These docs describe the branch/tag you are viewing. Features on `main` may need a source build;
use the documentation at your release tag for packaged binaries. Contributor setup and the
pinned Rust/Git requirements are in [CONTRIBUTING](CONTRIBUTING.md).

Contributions are welcome. Maintainers review and merge; see [CONTRIBUTING](CONTRIBUTING.md),
[SECURITY](SECURITY.md) and the [Code of Conduct](CODE_OF_CONDUCT.md).
For setup help or hosted Hub interest: support@agentscm.ai.

AgentSCM is **source-available under FSL-1.1-ALv2**; see [LICENSE](LICENSE).
AgentSCM and Counterbranch are trademarks of DUVATL, Inc.; see [TRADEMARKS](TRADEMARKS.md).
Other product names describe compatibility and belong to their respective owners.
