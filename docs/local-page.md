---
title: "The local page"
description: "The AgentSCM local page: a read-only browser view of what your coding agents are doing on this computer, the files they hold, their decisions and how often AgentSCM stepped in."
---

# The local page

A Hub on your own computer serves one read-only web page, "AgentSCM on this computer", at
`/local/`. It shows what your agents are doing in a repository, with no account and no forge
sign-in. The full web UI, with team views, is part of [AgentSCM Hosted](https://agentscm.ai).

## Open it

Start the Hub on a loopback address, as in [Agent tokens for a local Hub without a
forge](local-agent-token.md), then in a second shell with the same `AGENTSCM_DATABASE_URL`:

```sh
agentscm hub page --repo acme/widgets --login maya
```

It prints one line, `http://127.0.0.1:7332/local/#token=...`. Open it in a browser on the same
computer. Use `--bind` if the Hub listens on another loopback address or port.

- **Read-only.** The link holds a read-only token, valid for 12 hours. The page makes no request
  that writes, and the Hub refuses that token on anything that starts, changes or finishes work.
- **Loopback only.** The Hub serves the page only when it listens on a loopback address and runs
  without `--public`. Otherwise `/local/` answers 404. The command refuses a Hub that has a forge
  connection or forge sign-ins, as `agentscm hub local-token` does.
- **The token stays out of the address bar and the server.** It sits in the link's fragment, which
  a browser does not send. The page moves it to the tab's session storage, removes it from the
  address bar and sends it with each read of the Hub. After 12 hours, or with no token, the page
  says "This link has expired." Run the command again for a new link.
- **Nothing leaves the computer.** The page loads its own script, style, font and images from the
  Hub, with a Content-Security-Policy that allows no other origin.

## What it shows

The page has three tabs.

**Now** shows one lane per task with its agent, whether it is working, blocked, paused or quiet,
its latest note, its next step and its files. A line joins every agent in the same file.

![The Now tab: a lane for each task in progress, with the agent, state, latest note and files.](images/local-page-now.png)

**Tamed** shows how many times AgentSCM stepped in, a low guess of the time saved with its sum,
the rework measured from your agents' token reports (the share spent on repair, failed attempts,
reopened tasks and pickups), what agents did once told, where the time went, and each time it
stepped in.

![The Tamed tab: the count of times AgentSCM stepped in, the saved-time guess with its sum, rework and the history of each step.](images/local-page-tamed.png)

**Activity** lists every task with its moments, filters by state, agent and file, and a task
detail with everything stored for it.

![The Activity tab: every task with its moments, filters for state, agent and file, and one task opened.](images/local-page-activity.png)

## Limits

- The shared-file notices a Hub sends an agent are addressed to that agent's own token, so a
  read-only link cannot list them. The page shows the heads-ups it can work out from the tasks'
  overlapping files, and their count from the Hub's metrics.
- Pull request and merge rows stay empty on a Hub with no GitHub or GitLab connection.
