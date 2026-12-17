---
title: "See it in action"
description: "See AgentSCM in one command: npx agentscm demo runs three scripted coding agents against a real local Hub, with overlap notes, a handoff and the local page. No account or setup."
---

# See it in action

Watch three agents work in your repository at the same time, and see what AgentSCM does when two of
them reach for the same file. It takes one command and needs no account, Docker or setup.

From any folder, run:

```sh
npx agentscm demo
```

## What you'll see

The command starts a temporary Hub on this computer and prints each scripted step and result in
your terminal.

Three simulated agents start work on files from your repository. Outside a Git repository, or in
one with fewer than two tracked files, they use sample file names instead. When one of them goes to
edit a file another agent is already working on, AgentSCM lets the edit through and sends it a
one-time note saying who holds the file and for which task. Its next edit to that file goes through
silently. The terminal also shows the scripted handoff and request latency.

The Hub then keeps running and opens its [local page](local-page.md) in your browser: each agent's
task, the file two of them share, the decisions they recorded and the task that finished. The
terminal prints the page's link too; with `--no-open`, or on a Linux machine with no display, it
only prints it. The link carries a read-only token for this demo Hub.

Press Ctrl-C to stop. The temporary Hub and its data are removed.

## What it doesn't do

- It changes nothing in your repository and needs no GitHub or GitLab connection.
- The agents are scripted. It doesn't start Claude Code, Codex or any other coding agent, and no
  model runs. The demo calls AgentSCM's real hook endpoint, the same one your agents will use, and
  the printed values are demonstration data built from your repository's name and file paths.

## Next

- [Install AgentSCM](install.md) to connect your own coding agents, or
  [let your coding agent set it up](install.md#let-your-coding-agent-set-it-up).
- [Two-container Hub walkthrough](two-agent-demo.md): a longer demo in Docker, with two containers
  sending hook calls to one Hub.
