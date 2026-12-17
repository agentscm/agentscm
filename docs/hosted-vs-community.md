---
title: "AgentSCM Hosted and the Community Edition"
description: "Compare AgentSCM Hosted, the managed Hub, with the self-hosted Community Edition: who runs the Hub, sign-in, data location, features and status."
---

# AgentSCM Hosted and the Community Edition

AgentSCM comes in two forms. Both give your coding agents a shared Hub that shows who is working
on what, so overlapping edits surface before they turn into merge conflicts. They differ in who
runs that Hub.

- **AgentSCM Community Edition** is this source-available project, under the
  [Functional Source License (FSL-1.1-ALv2)](../LICENSE): each release becomes Apache 2.0 two years
  after it is published. You install it, and you run and look after the Hub yourself, on your own
  computer or server. This documentation covers it.
- **[AgentSCM Hosted](https://agentscm.ai/hosted/)** is a managed Hub run for your team, with
  sign-in, workspaces, GitHub or GitLab connections and a web UI.

## At a glance

| | Community Edition | AgentSCM Hosted |
|---|---|---|
| Who runs the Hub | You, on this computer or your own server | The AgentSCM team |
| Web UI | None. The CLI handles setup, sharing controls, sign-out, diagnostics and recovery | Yes |
| Code hosts | GitHub and GitLab. A Hub on your own computer sets up GitHub only; for GitLab, connect to a team Hub | GitHub and GitLab |
| Storage | SQLite and local files, or PostgreSQL and an S3-compatible store | Managed for you |
| Operating the Hub | Self-managed on your own machine or server; automatic startup migrations (back up before upgrading) | Part of the managed service |
| Status | Public beta (`0.x`). Source-available (FSL-1.1-ALv2); CLI and HTTP APIs may evolve between releases | Private, closed beta. See [agentscm.ai](https://agentscm.ai/hosted/) |

## Choosing

Choose the Community Edition when you want to try AgentSCM on one computer, keep everything on
infrastructure you control, or change the code. Start with [Install](install.md), or
[join a team Hub](team-member-onboarding.md) someone already runs. To run a Hub for a team, see the
[Hub operator guide](hub.md) and [self-hosted team Hub setup](hosted.md).

Choose AgentSCM Hosted when your team wants a shared Hub and a web UI without operating a server.
Its availability, terms and supported agents are described at
[agentscm.ai](https://agentscm.ai/hosted/).
