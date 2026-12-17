---
title: "Documentation"
description: "AgentSCM documentation: coordinate parallel coding agents (Claude Code, Codex, Copilot, Cursor, Gemini CLI) on one Git repository, catch overlapping edits and merge conflicts before merge, and cut rework, token and CI spend."
---

# Documentation

AgentSCM shows people and their coding agents who is working on what, what changed and what needs
attention next, alongside your existing Git repositories and GitHub or GitLab.

> The Community Edition (0.18) is released regularly on npm and GitHub. No repository migration is
> required (default quickstart writes nothing to your repos), hooks fail open if the Hub is
> unreachable, and Hub database migrations run automatically on startup (back up before upgrading).
> CLI flags and HTTP APIs can change between minor releases; see the [project README](../README.md)
> and [changelog](../CHANGELOG.md). Pages marked **experimental** describe shipped features that
> are opt-in or still being qualified, and may change. For a managed Hub with a web UI, see
> [AgentSCM Hosted](https://agentscm.ai/hosted/) (closed beta).

## Start here

- [See it in action](scripted-demo.md): one command shows three agents sharing your repository.
  No account, Docker or setup.
- [Install](install.md): set up this computer once, for every project and coding agent on it. Or
  [let your coding agent set it up](install.md#let-your-coding-agent-set-it-up).
- [Join your team's Hub](team-member-onboarding.md): connect to a Hub someone already runs.
- [How it works](concepts.md): the Hub, intents, hooks and Work, in plain English.

## More ways to set up

- [Guided setup](setup-guide.md): what quickstart detects, changes and leaves for you to confirm,
  and every flag.
- [The local page](local-page.md): see what your agents are doing in a browser on this computer, read-only.
- [Agent tokens for a local Hub without a forge](local-agent-token.md): try agents against your own
  Hub with no GitHub or GitLab sign-in.

## Coordinate work

- [Supported agents](agents.md): client support levels, setup and hook behavior.
- [Messages to your own agent session](agent-messages.md): sending through the Hub's browser-session routes to a running session, the Auto, Manual and Ignore modes, and how each client receives them.
- [Context source](context-source.md): one HTTP endpoint a Hub operator registers, which adds a few lines of context when a session starts and when it starts Work.
- [Repository memory](memory.md) (experimental): short notes agents write for later agents in the same repository, read on request, promoted only by a person other than the note's owner, and up to 5 promoted notes delivered at session start unless the operator sets `AGENTSCM_MEMORY_DELIVERY=off`.
- [Collision warnings](collisions.md) and [who holds a file](intents.md): see where agents overlap and who is working on a file.
- [Join an existing Hub](team-member-onboarding.md) or read the [Hub operator guide](hub.md).
- [Two-container Hub walkthrough](two-agent-demo.md): Docker, GitHub App and a repository you can connect are required.
- [Record a deployment from a script](record-deployments.md): one line in a deploy script so the Hub sees the merge go live.
- [Deployment](deployment.md): local and single-server operating choices. [Self-hosted team Hub setup](hosted.md) covers running a Hub on your own server (agent-guided). [AgentSCM Hosted and the Community Edition](hosted-vs-community.md) compares running your own Hub with the managed service.

## Catch up and inspect changes

- [Continuity preparation](continuity.md): retain local task context, run checks and save exact PR/MR drafts through a GitHub or GitLab disconnection.
- [Stand-up and catch-up](standup.md): durable ownership, checkpoints, blockers and handovers.
- [Relayed third-party text](design/relayed-text.md): threat model for text the Hub relays into agent contexts, what the Hub does about it and the rules for new features.
- [This computer](connect-this-computer.md): native setup, sign-in, sharing controls, diagnostics and recovery.
- [Repository explorer](repository-explorer.md): committed files, history and diffs without fetching or changing source.
- [Change walkthroughs](change-walkthrough.md): versioned authored explanations with exact before/after source and compact CLI context.
- [Change capture](change-capture.md): bounded action records, visible parent history and optional conversation sharing.
- [Work insights](work-insights.md): reported timing, usage and publication observations.
- [Agent source selection](advanced/agent-source-workflow.md): inspect and expand source selectively; fewer working-file bytes do not establish model-cost savings.

Work checkpoints and supported-skill evidence are agent reports. Capture receipts identify
observed actions and source; they are not independent verification or human approval.

## Reuse workflows and track commitments

- [Work outcomes and scope reservations](design/work-lifecycle.md): design for separating why Work ended from the advisory hold on its files.
- [Supported skills](design/supported-skills.md): experimental `pr-gate` v1 and its self-reported evidence.
- [Work reconciliation](design/work-reconciliation.md): durable exact-head prerequisite conditions, preserved reports, reassessment and scope disposition through HTTP, CLI and MCP.
- [Immutable local CI plans](advanced/local-ci-plans.md): experimental command-first requirements, exact source bindings and independent coverage checks; execution adapters remain separate.
- [Productive actions](advanced/productive-workflow-actions.md) and [pipeline rules](advanced/pipeline-rules.md): bounded artifacts and operator-local post-merge workflows, separate from native admission.
- [Portable responsibility](advanced/portable-responsibility.md): continue enrolled Work through installed Claude Code and Codex clients on one Unix computer.
- [Operating policy](advanced/operating-policy.md): draft, inspect, rehearse and explicitly activate rules for managed post-merge work.
- [Intent review](advanced/intent-review.md): advisory assessment and correction tracking for Git Work.
- [Living Promises](advanced/living-promises.md): owner-authorized commitments and advisory agent reports.
- [Slack capability map](slack-capabilities.md): private shared-status queries, optional bounded reminders, coordination messages and current qualification limits.

## Native workflow (experimental)

- [Architecture and trust boundaries](architecture.md)
- [Claude Code workflow loop](advanced/claude-code-workflows.md)
- [Community workspace pilot](advanced/community-workspace.md)
- [GitHub merge queues](advanced/github-merge-queue.md): restricted single-entry group support; stacked groups and live qualification remain open.
- [Usage telemetry: data and controls](telemetry.md)
- [Roadmap and proposed work](roadmap.md)

These native workflow features are opt-in experiments for trusted teams. They do not provide a
production service, a hostile-code security boundary or a qualified scale claim.

## Reference and help

- [CLI reference](reference/cli.md) and [HTTP API](api.md)
- For setup, sign-in and connection problems, start with [install](install.md), [guided setup](setup-guide.md)
  or [team member onboarding](team-member-onboarding.md#verify-trust-and-behavior).
- [Contributor testing](contributor-testing.md), [releasing](releasing.md) and the
  [contribution guide](../CONTRIBUTING.md)
- [Security policy](../SECURITY.md)

The [full documentation source](https://github.com/agentscm/agentscm/tree/main/docs) includes advanced
workflow, integration and implementation details beyond this guided set.
