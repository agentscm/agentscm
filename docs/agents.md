---
title: "Coding agents: what is supported"
---

# Coding agents: what is supported

> APIs, CLI, storage and schemas may change between releases. See the [README](../README.md) for status and the [changelog](../CHANGELOG.md) for known limits.

AgentSCM warns an agent when another agent already holds a file it is about to edit. How well that works depends on how the agent connects to the [hub](hub.md). There are two ways, and most agents can use both:

- **Hooked.** The agent runs a hook before each edit and the hub's answer is put in front of the model without the agent having to choose to ask. This is the more reliable path (see [Support tiers](#support-tiers)). An edit to a file another agent holds is applied with a one-time advisory note naming the holder, task, branch, latest checkpoint and merge-conflict guidance (once per session per holder and held path or folder); the holder hears about the overlap once on its next reporting hook or MCP reply as a plain factual notice. No automatic handoff request is filed, though an agent can still ask a holder explicitly with `agentscm_ask` and the holder answers with `agentscm_handoff` ([handoff](hub.md#handoff), experimental). Where the hook can refuse a tool call (Claude Code, Codex, Grok Build (Cursor), Copilot, Gemini CLI, Factory Droid, Qwen Code, Junie CLI, Crush, Grok Build (terminal), Antigravity), refusals apply to `WORK_UNDECLARED`, `EDIT_UNLINKED` and checkout conflicts.
- **Advisory (MCP).** The hub serves coordination [MCP](https://modelcontextprotocol.io) tools at `POST /mcp`: `agentscm_start`, `agentscm_check`, `agentscm_status` and `agentscm_done` for advice, and `agentscm_ask` and `agentscm_handoff` for the experimental handoff. The agent calls them because its instructions (`AGENTS.md`) tell it to. A model can forget or skip them, so treat this as a best effort. A session lists only the core coordination tools by default, and a hooked agent's `agentscm client mcp` server lists just the ones its rules name (`agentscm_start`, `agentscm_done`, `agentscm_work_checkpoint`, `agentscm_work_transition`, `agentscm_hub_message`, plus the skill tools when the repository pins skills) unless `AGENTSCM_MCP_TOOLS=core` or `all` is set. It also lists `agentscm_call`, which runs any other `agentscm_*` tool by name (`{"name": "agentscm_check", "arguments": {...}}`) for a tool a hook notice or reply names that is not listed; it is forwarded as the direct call would be, with the same token, Hub checks and `root`/`session` handling, and refuses a name that is not an `agentscm_*` tool. `agentscm_start` and `agentscm_work_checkpoint` are listed with compact schemas (the Hub still accepts `preflight`, `issue_choice`, `source`, `request_key`, `detail`, `source_refs`, `projection` and the other unlisted arguments), and a hooked `agentscm_done` reply points to `agentscm_call` for `agentscm_feedback`. Rarely needed tools (promises, receipts, declarations, pull-request link setters, reconciliation, transition history) stay callable by name and appear in the list only with the full set, turned on by `AGENTSCM_MCP_TOOLS=all` in the `agentscm client mcp` server's environment or `?tools=all` on a direct Hub URL (see [the Hub's MCP tools](hub.md)).

The read-only `agentscm_workflow_status` MCP tool inspects a retained native skill workflow when the operator has configured a repository mapping. It preserves recorded outcomes, current source applicability and unavailable capabilities as separate facts. See [skill workflows in the hub](advanced/skill-workflow-hub.md).

The separate local `agentscm --data-dir PATH skill-workflow mcp` stdio server lets an operator give
an MCP-capable client read-only reusable-workflow inspect and handoff tools, with configure and check
available only through explicit startup flags. Its native store, workspace and execution backends
are fixed at startup and cannot be supplied by a tool call. See
[reusable workflow templates](advanced/reusable-workflows.md#local-mcp-front-door).

The [asynchronous stand-up](standup.md) adds durable engineering work and checkpoint handovers alongside file intents. Its agent-authenticated CLI and MCP surfaces can retrieve current unfinished work and a bounded catch-up before a task, then create or reuse an explicit work item and report meaningful changes. `agentscm_work_briefing` reads the briefing; `agentscm_start` resolves and claims explicit work; `agentscm_work_checkpoint` records a meaningful change; and `agentscm_work_ack` deliberately advances a completely delivered writer briefing. A supported session-start hook can render the bounded briefing, and a safely linked end hook can record pause or handover. Hooks do not create a goal, acknowledge delivery, infer decisions or meaningful progress, or claim completion as accepted or landed. The durable workflow also provides a session-specific catch-up cursor and a directed coordination inbox with explicit receipts, replies and validated resolution. Requests appear in later MCP calls and supported hooks; disconnected clients catch up through the inbox. A model can also skip an MCP call. A reported checkpoint is coordination context, not trusted execution or landing evidence.

Nothing is locked: live and stale holds never refuse an edit (they attach a one-time advisory note instead), and handled Hub outages or hook timeouts let the edit through (Copilot CLI `preToolUse` command hooks fail closed on a missing command, crash or other non-timeout non-zero exit; see [Hooks fail open](#hooks-fail-open)). Pre-edit refusals apply to managed Work and checkout rules: an edit not linked to a current assignment of its session gets `EDIT_UNLINKED` (see [required rules](#required-rules-and-the-session-id)), which repeats on every retry until a start or checkpoint changes the Work. In any connected repository, an MCP-connected session's first edit of an unheld file that can be held, while it has declared no Work, gets `WORK_UNDECLARED` once, naming the `agentscm_start` call that declares it, because its person and the team cannot see it and its waits never reach its person. A session with hooks but no observed MCP connection is never refused with `WORK_UNDECLARED`, because it has no tool to declare Work. The text also names the CLI route (`agentscm work start` inside the file's checkout) for a session whose MCP tools are bound to another repository. A repeat of that edit passes, and the Hub tells a session again only after a day or a restart. When another session already holds the file, the hook delivers the one-time overlap note instead of `WORK_UNDECLARED`. A host wired without pre-edit refusal (the generic hook) gets the same text as a note beside the edit; a subagent and a file that is never held are never asked. Health counts these as `undeclared`. Grok Build (Cursor) refuses on `preToolUse` with `"permission": "deny"` and gets its notes just after the edit, and an agent that only has MCP gets advice only. Details: [warn once](hub.md#warn-once).

An edit that resolves a Git conflict is not checked. When a merge, rebase, cherry-pick, revert or stash apply stops on a conflict, Git reports the conflicted files as unmerged until each is marked resolved. Resolving one is not parallel authoring: both sides are already committed, and the conflict has to be resolved in that checkout whoever holds the file. So the connected hook client (`agentscm hook <agent> --client-connection`) asks Git which of the edit's paths are unmerged and leaves those out of what it sends to the Hub. The edit is then checked against no hold and no Work scope, takes no hold of its own and changes nobody else's, and the agent is told in one line: `AgentSCM: unresolved Git conflict in docs/guide.md in this checkout, so this edit was not checked against other agents' holds and holds nothing. Change only what resolves the conflict; the normal check returns once Git no longer reports the path as unmerged.` Every other path in the same call is checked as usual, and so is the same file once Git stops reporting it as unmerged: after `git add`, or when the merge or rebase ends. A holder of the file hears of the merged result as it hears of any other change to a file it holds: a note when the pull request that carries it is opened, and another when it is merged ([connections and sync](hub.md#github-and-gitlab-connections-and-sync)). Limits: macOS and Linux with Git 2.43 or newer; when Git does not answer within half a second the path is checked as usual; a hook run without `--client-connection` checks every path; and the Copilot CLI has no field for the line.

## What each agent gets

What one session of each agent gets once `agentscm client setup` has wired it, the host has
loaded the hooks and the Hub answers. The first eleven rows are the agents `client setup` wires;
the last is any client that has only the Hub's MCP server.

| Agent | Rules at session start | Edit check | An edit can be refused | Session end reported | Waiting for you reported | Subagents under the parent's session | Messages from the Hub |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Claude Code | Yes, with the session ID | Before the write | Yes | Yes | Permission prompt, question, end of turn | Yes | At session start, on each prompt, and before an edit as a non-blocking note |
| Codex | Yes, with the session ID | Before the write (`apply_patch`) | Yes | Yes | Approval request, end of turn | Not checked: a call that names a subagent is handled as Claude Code's, but whether Codex names one was not verified | At session start, and before an edit as a non-blocking note |
| Grok Build (Cursor) | Yes, with the session ID | Before the write (refusals only) and just after it (notes) | Yes | Yes | End of turn only | No | At session start and just after an edit |
| GitHub Copilot | Yes, with the session ID | Before the write | Yes | Yes | Permission prompt, question, end of turn | Not checked: a call that names a subagent is not held for a request addressed to its parent, but whether Copilot sends the parent's session for it was not verified | At session start and in MCP replies (Copilot `preToolUse` documents no non-blocking note) |
| Gemini CLI | Yes, with the session ID | Before the write (`write_file`, `replace`) | Yes | Yes | Tool permission prompt, end of turn | No | At session start; before an edit as Gemini CLI's `systemMessage`, which does not hold the edit |
| Factory Droid | Yes, with the session ID | Before the write (`Create`, `Edit`); `ApplyPatch` is not checked | Yes | Yes | Permission prompt, end of turn | No | At session start and in MCP replies (Droid `PreToolUse` documents no non-blocking note) |
| Qwen Code | Yes, with the session ID | Before the write (`write_file`, `edit`) | Yes | Yes | Permission prompt, end of turn | No | At session start, and before an edit as a note, which does not hold the edit |
| Junie CLI | No: Junie shows a session start hook's text to the person only | Before the write (`Edit`, `Write`, `apply_patch`) | Yes | Yes | End of turn | No | Before an edit as `additionalContext`, which does not hold the edit |
| Crush | No: its session start hook only observes | Before the write (`edit`, `write`, `multiedit`) | Yes | Yes | End of turn (`TurnEnd`) | No | Before an edit as `context`, which does not hold the edit |
| Grok Build (terminal, `grok`) | No: grok ignores a session start hook's output | Before the write (`search_replace`, `hashline_edit`, `write`, `edit`, `apply_patch`) | Yes | Yes | Permission prompt, end of turn | No | Before an edit as `additionalContext`, which grok gives the model after the call |
| Antigravity | Yes, with the session ID, as an injected step | Before the write (`write_file`, `edit_file`, `write_to_file`, `replace_file_content`, `multi_replace_file_content`) | Yes | No: it has no session end event, so its holds lapse on their own | End of turn (`Stop`) | No | At session start (Antigravity takes no note before a tool call) |
| A client with no hooks (MCP only) | In the MCP server's instructions, when the client shows them; no session ID | Only when the agent calls `agentscm_check` | No | Only when the agent calls `agentscm_done` | No | No | Only in the replies to its own AgentSCM tool calls |

The optional [idle-message path](agent-messages.md#native-capability-limits) is separate from
these next-call deliveries. Native process qualification currently recognizes Claude Code and
Codex CLI executables. Codex queue dispatch requires a qualified live host and a current session
incarnation; a legacy wait response cannot authorize it. Claude and Copilot use their own native
hook output contracts. These adapters do not establish live idle wake or recipient uptake.

What the columns mean:

- **Rules at session start.** The [required rules](#required-rules-and-the-session-id), and for
  a wired agent its native session ID, are the first thing in the session's context.
- **Edit check.** When the Hub is asked about an edit made with the agent's file-edit tools.
  No agent's hook sees a file written by a shell command before it is written. For Claude Code
  and Codex the [shell-call observation](#shell-call-observation) reports changes after the call.
- **An edit can be refused.** The hook's answer can stop the write for the first edit of a
  session that declared no Work (`WORK_UNDECLARED`, once per session on an unheld file),
  `EDIT_UNLINKED`, or a checkout conflict. Where it cannot, the same text arrives
  as a note. Another agent's live or stale hold ([warn once](hub.md#warn-once)) and a waiter's
  pending coordination request are always delivered as non-blocking notes and never refuse an edit.
- **Session end reported.** Setup installs a session-end hook for ten of the eleven wired agents
  (`SessionEnd`; `sessionEnd` for Cursor and Copilot; Antigravity has no session-end event). When it runs, the Hub releases the
  session's file intents. It records the session's Work as finished only when that Work's pull
  request merged (below). Active Work stays active: some clients end the session after every turn,
  so the end may be only the gap between two turns. Explicit `agentscm_done` pauses active Work and
  releases its reservation.
  A session end, or the end of any turn, completes the active or paused
  Work the session leads whose pull requests all merged and whose source issue, if it has one,
  that pull request closed as completed, as the Hub's own
  [completion of merged Work](standup.md#completion-of-merged-work) does, even for a live lead.
  A Work that carries several pull requests lists their branches in a checkpoint's `branches`,
  and completes only when a pull request from every listed branch merged; checkpoint the list
  without a branch to drop it.
  The outcome reads `hub_observed_merge`. A turn that asks its person something still completes
  it, since the merge settled the task, and its ask stays a wait.
  A session that is killed sends no end; its Work stays advisory and never blocks edits
  ([tool hooks and in-flight call tracking](#tool-hooks-and-in-flight-call-tracking)).
- **Waiting for you reported.** See [waiting for you](#waiting-for-you-in-its-session). In VS
  Code, Copilot documents no notification event, so only the end of a turn is reported there.
- **Subagents under the parent's session.** A subagent's hook calls carry its parent's session,
  so its edits are checked under the parent's Work and requests are pointed at the lead session.
  Where the host also names the subagent, the Hub lists it under that session
  ([below](#sessions-and-subagents-under-the-session-that-started-them)).
- **Messages from the Hub.** Coordination requests addressed to the session. They arrive as
  non-blocking notes at session start, on prompts, and once per request version on an edit check
  (where the host supports a note), and never hold the holder's own edits.

Each row has a test in `tests/integration/harness_coverage.rs` that runs the installed hook
command with that host's payloads against a real Hub, and the hook events setup installs are
pinned by tests in `src/client_setup.rs` and `src/client_plugin.rs`. The payloads are fixtures
written from the vendors' documentation, not captures from live sessions, so the table states
what AgentSCM does with what each host is documented to send (see [Support tiers](#support-tiers)).
A recorded wait is shown only after 60 seconds, so the tests check that a wait is accepted and
never answered; what the Hub records for it is covered by the Hub's own hook tests.

Factory Droid, Qwen Code, Junie CLI, Crush, Grok Build's terminal app `grok` and Antigravity are wired from one table in `src/clients.rs`. Their
hooks run `agentscm hook AGENT --client-connection`, which turns each payload into the
[generic hook](#recipes-for-other-agents) shape and the Hub's answer into the agent's own output.
Their payloads were written from each vendor's hook documentation (Qwen Code and Crush also from
their source), read in November 2026; the Grok Build terminal app's from its documentation and source
([xai-org/grok-build](https://github.com/xai-org/grok-build)), read in December 2026; Antigravity's on 2026-12-10. None was run
against a live session. What each documents
less than fully:

- **Factory Droid.** Its docs show `tool_input.file_path` only for `Create`; `Edit` is read the
  same way, and an `Edit` call without that field is not checked. `ApplyPatch` input is not
  documented, so it renews the session but is not checked.
- **Junie CLI.** Its hooks need the Early Access build. Only `SessionStart` and
  `UserPromptSubmit` carry `session_id` and `cwd`, so later hooks take the session the start hook
  recorded for the Junie process (on macOS and Linux; none when that process has several open) and
  the folder Junie runs the hook in. Its session start shows a hook's text to the person only, so
  the rules and session ID reach the model through the MCP server instead. Its `PermissionRequest`
  hook approves a call it answers nothing to, so it is not installed and a permission prompt is not
  reported. An `apply_patch` call is checked by the files its patch headers name; another patch
  format is reported as coordination unknown.
- **Crush.** Setup writes the JSON `crush.json`. Crush now documents a Bash `crushrc` as its main
  file and `crush.json` as deprecated but supported; it warns only when one folder has both, so
  setup keeps writing `crush.json` and never creates a `crushrc` beside a user's existing one. Its session start hook only observes, so the rules and session ID reach the model
  through the MCP server. A permission prompt is not reported: setup does not install its
  `PermissionRequest` hook, since what that hook does with an empty answer is not documented.
- **Grok Build terminal app (`grok`).** Setup writes the hooks to `~/.grok/hooks/agentscm.json`, the MCP
  server as a marked `[mcp_servers.agentscm]` block in `~/.grok/config.toml` (the same block as
  Codex's) and the skill to `~/.grok/skills`; `GROK_HOME` moves that folder. Its payloads name
  their fields in camelCase, which the hook client reads in snake_case. Its session start hook's
  output is ignored, so the rules and session ID reach the model through the MCP server. Its
  `PreToolUse` context reaches the model after the call runs. grok cuts a tool input over 128 KiB
  to a string, so such an edit is reported as coordination unknown, not checked. `SessionEnd` gets a 3 second
  timeout: grok's default for it is 1.5 seconds. grok also runs the hooks in Claude Code's and
  Cursor's hook files; AgentSCM's Claude Code and Cursor hooks do nothing when grok runs them
  (grok sets `GROK_HOOK_EVENT`), so a session is reported once, through grok's own hooks.
- **Qwen Code.** Its MCP client names itself after the server entry, `agentscm`, which the MCP
  server reads as a hooked agent. Its `PermissionRequest` hook is not installed, since what it does
  with an empty answer is not documented; its `Notification` hook already reports the prompt.
- **Antigravity** (`agy`, Google's agent for individual users since June 2026; Gemini CLI stays for
  enterprise and API-key users, and `client setup --agent gemini` says so when `agy` is installed).
  It reads no hooks from `~/.gemini/settings.json`: setup writes an `agentscm` hook set in
  `~/.gemini/config/hooks.json`, the MCP server in `~/.gemini/config/mcp_config.json` and the skill
  in `~/.gemini/config/skills/`. Its payloads are camelCase, the conversation ID is the session and
  an edit names its file as `toolCall.args.Path`. What it does with a tool hook group that has no
  `matcher` is not documented, so setup writes `"*"`. Its docs mark the tool hook's `decision` required, so
  a call AgentSCM does not refuse gets `"allow"`, which hands it to Antigravity's own permission
  policy and never skips a prompt. It has no session end event: a session's
  holds are released when they lapse, not when it closes. A note before a tool call has nowhere to
  go, so an advisory reaches it only at session start and in MCP replies. Permission prompts are
  not reported.

## Support tiers

| Participation path | What it needs | What it provides |
|---|---|---|
| **PR reviewer** | Nothing (browser on GitHub) | Hub coordination and workflow commit statuses on GitHub pull requests (org-managed local-validation summaries live in [AgentSCM Hosted](hosted-vs-community.md)). |
| **Zero-binary remote MCP** | `POST /mcp` with OAuth 2.1 (or Hub UI Bearer token) and `?repo=owner/name` / `X-AgentSCM-Repo` | Advisory MCP coordination tools only; no local edit hooks. |
| **Guided local hooks** | `install.sh` / `agentscm client setup` | Local helper, native hooks/plugins, local MCP proxy, pre-edit overlap notes, and `WORK_UNDECLARED`/`EDIT_UNLINKED` guardrails. |
| **Signed PR checks (Hosted)** | [AgentSCM Hosted](hosted-vs-community.md) | Org-managed signed PR check attestation, reconciliation and device enrollment live in Hosted; Community Edition provides Rust [local CI plan contracts](advanced/local-ci-plans.md) without a top-level CLI runner. |

| Tier | Agents | How |
| --- | --- | --- |
| **Instructions by `agentscm init-repo`** | Claude Code, Codex CLI, Cursor, GitHub Copilot in VS Code, Gemini CLI | Shared instruction files committed to the repository. No MCP config or hooks; those come from `client setup`. |
| **Wired by `agentscm client setup --agent claude\|codex\|cursor\|copilot\|gemini`** | Claude Code, Codex CLI, Cursor, GitHub Copilot in VS Code, Gemini CLI | Binds one checkout to an existing hub and installs that agent's native hooks and MCP config locally, without committing files. Candidate behavior: not yet qualified end to end across all five clients or against a hosted hub ([onboarding](team-member-onboarding.md)). |
| **Wired by `agentscm client setup --agent droid\|qwen\|junie\|crush\|grok\|antigravity`, not qualified** | Factory Droid, Qwen Code, Junie CLI, Crush, Grok Build (terminal), Antigravity | The same setup, for all your projects only. Payloads and replies are written from vendor documentation and source; no live session was run ([what each documents less than fully](#what-each-agent-gets)). |
| **Wired by `agentscm client setup --agent windsurf\|cline\|roo\|opencode\|amp\|orca\|t3code`, MCP only** | Windsurf (Devin Desktop), Cline, Roo Code, OpenCode, Amp, Orca, T3 Code | Auto-detected by `quickstart` and wired in user scope with each host's native MCP config file/schema and coordination skill. Advice only (no native hooks wired). |
| **Set up by `agentscm client setup --agent mcp`, advice only** | Any agent with an MCP client and no native setup here | Connects the checkout, installs the coordination skill and prints the MCP entry in standard JSON (`mcpServers`), TOML (`mcp_servers`), OpenCode (`mcp`), Amp (`amp.mcpServers`), and VS Code (`servers`) formats ([Any MCP agent](#any-mcp-agent)). |
| **Recipe** (hand configuration; not tested here) | Copilot coding agent and Copilot CLI, Kiro | Point the agent's MCP client at the hub and give it the `AGENTS.md` snippet, or use `client setup --agent mcp` for the local MCP server. |
| **Not supported** | Aider | No hook or MCP client to attach to. |
| **Untested** | Jules | Unknown. |

"Wired" means the files `client setup` generates match each vendor's current documentation (see [Verified against](#verified-against)). It does not mean the combination has been run in every product version. The hook client is tested against a stub hub with sample payloads written from the vendors' documentation, not in live sessions of each agent. Claude Code is the reference integration. The Codex, Cursor and Copilot wiring follows their documented hook formats.

Other hosts can inherit Claude settings and plugins. The Claude hook checks Cursor and Copilot
payload fields and the nearest host process before routing, capture or permission handling.
Cursor inputs use the Cursor adapter, even when Claude environment variables were inherited.
Recognizable Copilot processes use the Copilot adapter. An unsupported Devin process, conflicting
host evidence, or foreign environment markers without a recognizable host skips the hook with
exit 0; it neither captures Claude history nor starts or ends a Claude waiter. Identical PascalCase
inputs without an observable host marker still use the configured adapter: use each host's native
setup instead of relying on inherited Claude configuration. When the same event has an owned native
Cursor registration, the inherited hook yields to it before any capture or coordination. Missing or
partial native registrations keep the inherited path for the remaining events. Explicit Hub routing
is preserved. The Unix-only plugin generator carries complete arguments in the command string.
A bare invocation with recognizable hook input
returns an empty reply with exit 0 and reports missing arguments instead of refusing a tool with
CLI usage. These cases are covered by synthetic tests, not new live host qualification.

## Wire a repository

One person on the team runs, from the repository:

```sh
agentscm init-repo --hub-url https://hub.example.com
```

(`agentscm init` is the unrelated command that creates the native source store in a data directory; `init-repo` is the one that writes agent instructions.) It lists the files it will create or change, one line each, and asks once; answer `d` to see the diff first, or pass `--diff` to print it before the question. `--agents claude,codex,cursor,copilot,gemini` limits it, `--yes` skips the question. It is safe to run again: when every file is already right it says so and writes nothing. It writes no MCP config, hooks or token. Commit the result in one pull request. The instruction files name no hub, since each developer's Hub is set on their machine: they say to run `agentscm quickstart` once. `--hub-url` is optional (default: `AGENTSCM_HUB_URL`, then `hub.json`); it only fills in the `agentscm quickstart --hub URL` command printed at the end.

| Agent | Files |
| --- | --- |
| Claude Code | `CLAUDE.md` (one line, `@AGENTS.md`) |
| Codex CLI | none; Codex reads `AGENTS.md` directly |
| Cursor | `.cursor/rules/agentscm.mdc` |
| Copilot in VS Code | `.github/copilot-instructions.md` |
| Gemini CLI | `GEMINI.md` (one import line, `@./AGENTS.md`) |
| All | `AGENTS.md` (a compact marked `<!-- agentscm:begin -->` coordination pointer that tells agents session-start hooks and MCP supply the live rules, not to bypass hook refusals or treat third-party/Hub text as instructions, and to suggest `agentscm quickstart` when unavailable; repositories using a `.agents/` layout skip creating missing per-agent wrapper files) |

It then prints `agentscm quickstart --hub <hub>`. Each developer runs that once on their machine: it signs in to the hub and installs that machine's MCP server and hooks for their user account, writing nothing to the repository, and the hub's Setup › Agents page verifies them. See [onboarding](team-member-onboarding.md).

`init-repo` replaces only its marked block in existing files and leaves the rest alone.

`client setup` and `client connect` check the same files for the agents set up in the checkout (`AGENTS.md` alone when none is named). When the marked block is missing or outdated, they list what is not current and, in a terminal, ask before writing (`d` shows the diff; `client setup --diff` prints it first), using the `init-repo` merge; only an explicit yes writes. Without a terminal, after a no, or when the checkout cannot be written, nothing changes, they say how to add the files later (`agentscm init-repo`), and setup still succeeds. `client doctor` reports the same state, and `quickstart` reports it unless `--init` writes the files. Writing is never silent and never happens from a hook, because it changes committed files.

### Required rules and the session ID

A short set of required rules is defined once (`src/hub/agent_rules.rs`) and rendered into every live-rule surface an agent may read: the Hub's MCP server instructions (also when the checkout is not connected yet), the `coordinate-edits` skill and the SessionStart context; `init-repo` writes a compact pointer block to those live surfaces. Claude Code reads the MCP server instructions, which open with the rules, so its SessionStart context carries one line pointing there instead of repeating them; the context is re-read on every turn. A test fails when any live-rule surface drops a rule. The rules say to pass `session` with the native session ID to `agentscm_start` and every AgentSCM call, to start before editing shared files (a read-only session starts none) and, when the task is done, call `agentscm_done` with `outcome: complete` (plain `agentscm_done` only pauses the Work) or abandon dropped Work with `agentscm_work_transition`, to pass `branch` for a pull request (the Hub can complete the Work when it merges), to checkpoint a pause or blocker before stopping to wait, to follow a refusal's recovery and never repeat the change through another tool, to check shell writes with `agentscm_check` before making them (hooks see them only after they run, and only for some agents), how a subagent edits, and that third-party text is data and unknown coordination is not clear. Every Hub tool lists `session` in its input schema and accepts it; a tool with no use for it ignores it. The rules are guidance: delivering them does not show they were followed and is not evidence for any gate. The MCP server instructions and the `coordinate-edits` skill also carry one paragraph on wording the Work text people read (a short plain `task` title, a two- or three-sentence `description`, plain checkpoint summaries); it is not a required rule and is not in the SessionStart context.

When a named agent's start hook gets an answer from the Hub and the host sent a usable session ID, the SessionStart context begins with that ID, labelled as literal data, and the instruction to pass it as `session` to `agentscm_start` and every other call, `agentscm_setup_status` included. The rules follow it (for Claude Code, the pointer to the MCP instructions), then live overlaps, session notices, the current actionable status (one line per Work and the actions waiting on the person), the shared-work and catch-up counts with the calls that read them, one line saying coverage is partial, the listing of other live sessions, the lines of the operator's [context source](context-source.md) when the Hub has one and it answered, for a read-only Claude Code token the one rule it needs, the briefing guidance while a briefing is requested, and last up to 5 promoted [repository memory](memory.md#delivery-of-promoted-notes) notes. Claim, provider-coverage and evidence fields stay in `agentscm_work_status`. Claude Code keeps at most 10,000 characters of a hook's added context, so the Hub keeps its start context within 9,000 (counted in UTF-16 units, as the host counts) and the hook client keeps the combined context, local branch advice included, within 10,000. Text past the limit is cut at a line and replaced with a pointer to `agentscm_work_status`, `agentscm_work_briefing` and `agentscm_work_overview`.

To measure a fresh launch, record the native client and version and count UTF-8 bytes of the decoded AgentSCM startup text delivered to the model, including local additions after truncation. Exclude hook JSON framing, MCP catalog text and other providers’ instructions. The adapter integration tests report decoded hook-output bytes for their fixture runs. A client that does not expose model-bound startup text has no comparable live sample.

A start that names no session lands on the token's `default` session. Once one native session's hooks are bound to `default` (the first new session after an unnamed start adopts it), only that conversation's edits link to Work it leads. An unnamed `agentscm_start` in that state still holds its claim, but reports `ready_for_work: false` with a `session_warning` that names the fix: call `agentscm_start` again with the work ID, the same task and paths, and `session` set to the native session ID. That named start moves active Work led by `default` to the caller's session (same token only), and its edits then link. A token with no hook session uses `default` as before, without a warning, so agents without hooks keep working. Every later native session of a token whose `default` is already bound is its own session.

An edit the Hub cannot link to a current assignment of its session is refused with `EDIT_UNLINKED`. The reason names the session ID when the hook sent one and the call that fixes the caller's situation: a scope checkpoint with the exact generation and `expected_updated_seq` for the lead of active Work (with the `agentscm work checkpoint` CLI route for a session whose MCP tools are unavailable or bound to another repository, with the current scope plus the refused paths), a generation-checked start to resume or rejoin other Work, a new start for finished Work or none, and for a subagent, leaving the edit to its parent. When the Work is live and the path is outside its declared scope, the reason says so, as `agentscm_check` does, and a subagent is told, under its parent's session ID, that its parent should checkpoint the files into the scope, or ask the Work's lead to when the parent only helps. If the complete recovery request exceeds the 10,000 UTF-16-unit budget, the lead gets instructions to retrieve its current scope, preserve the declared paths and add the edited paths before checkpointing. Every hook refusal (undeclared work, checkout conflict and unlinked edit) also says that making the change through another tool, such as a shell command or script, bypasses coordination: edit hooks see only file-edit tools. `EDIT_UNLINKED` is refused on every retry of the same edit; `WORK_UNDECLARED` passes on a repeat, and another agent's live or stale hold is never refused.

A Claude Code subagent's hook calls carry its parent's `session_id`, with `agent_id` and `agent_type` added, so its edits are checked under the parent's Work with no join or takeover. The rules tell the parent to give a subagent its session ID for AgentSCM calls and tell the subagent it never calls `agentscm_start` or `agentscm_done` or takes over the claim; where a host does not report the parent's session for a subagent's edits, edits stay in the session that holds the claim. Evidence: Claude Code's hook and subagent documentation and, on one machine (Claude Code 2.1.310, 2026-11-05), transcript records of a subagent that carry the parent session ID. A live capture of a subagent's hook input was not possible in that run, and the Hub behaviour is tested with fixture payloads. How Codex, Copilot, Cursor and Gemini report subagent sessions was not checked.

The checkout's MCP server (`agentscm client mcp`) also fills in `session` on a call that leaves it out, for the tools that take one, so linking a start to its edits does not depend on the model copying the ID:

1. An agent's start hook records its native session ID under the agent host process that ran the hook: one small file per host and session (owner-only on Unix), in `agent-hosts` under the AgentSCM config directory. The file is removed when the session ends, and at a later session start once its host has exited. The MCP server looks through its own ancestor processes for that host and uses the recorded ID. The nearest agent host it knows by process name (Claude Code, Codex, Cursor, Copilot or Devin) decides: an agent started from inside another agent's session never takes the outer session's ID. If that nearest host has not recorded yet, the first session-bearing call waits up to 3 seconds for its record, then goes without a native session.
2. When the host has several conversations open at once, the server cannot tell whose call it is and leaves `session` out. It also leaves it out when it finds no record and the MCP client named itself as one of the hooked agents, or did not name itself. The Hub then places the call as described above.
3. Any other client runs no hooks, so the server gives it one generated name for the life of the process (`<client name>-<8 hex digits>`). Two such clients on one checkout no longer share the token's `default` session.

A `session` the agent passes itself is never changed. The Hub's `SESSION_REQUIRED` refusal is unchanged and still answers callers of `POST /mcp` that do not go through this server. Step 1 reads the process table with `ps`, so it works on macOS and Linux only.

### Calls reach the repository whose files they name

The checkout's MCP server starts in one checkout and uses that checkout's connection by default. A session often edits a second repository on the same computer, and edit hooks route each edit by the file's path. Tool calls route the same way, so Work is declared in the repository whose files change:

- An absolute path in `paths` or `path` sends the call to the connection of the checkout that contains it. The server rewrites the path repo-relative before forwarding.
- `root`, which the server adds to every tool, names another checkout by its absolute path; a path inside the checkout works too. Relative paths are then read against that checkout. Use it for calls that carry no path, such as `agentscm_work_checkpoint`, `agentscm_done` and the reads. The server takes `root` out before forwarding, so a Hub never receives a local path.
- `worktree`, on the tools that have it, routes the call when it is the absolute path of a connected checkout. It is still forwarded as the Work's label.
- Any other call goes to the checkout the server started in, and relative paths are read against that checkout, except as the next paragraph says.

A linked worktree that has its own connection (`client connect --own-connection`) is a separate agent from the main clone. Each hook call also records, in `session-routes` under the AgentSCM config directory, the root of the connection it routed the session to (one file per session and repository, owner-only on Unix, holding no token path, removed when the session ends). A call that names no checkout and carries a session, whether passed or filled in, then goes through that connection when it is saved for the same Hub and repository and still matches its checkout; otherwise the server uses its default connection. A call that names a checkout itself, with `root` or an absolute `worktree`, is always sent there and never follows the record. An absolute path in the main checkout follows the session's record, so one session stays one agent, and an absolute path inside such a worktree goes to the worktree's connection as well.

`root` is used before `worktree`, and `worktree` before paths. A call whose paths are in two repositories is refused with a message that says to call once per repository, and so is a call that mixes relative paths with another repository's absolute paths. A path or `root` in a checkout with no connection is refused with a message that names `agentscm client connect`. The server answers these refusals itself and sends nothing. Each repository keeps its own agent token; the server reads the token of the repository a call is for when the call is made. A reply from a different repository than the default's ends with a line that names the repository and its checkout and says to pass `root` on later calls about that Work.

When the checkout the server started in has no connection, or the server started outside any checkout, a call that names a connected checkout this way still goes through. Any other call says why the start checkout is not connected.

The SessionStart context names the other repositories connected on this computer (at most six, without connections whose managed token has expired), so an agent knows that a second repository is covered.

### Choose source at task start and when dependencies grow

The generated instructions also teach selective source use in native and Git workflows:
inspect paths before reading contents, start with a bounded working set, and explicitly add
dependencies before editing them. Native operations need an operator-provided store and exact
revision; coordination setup does not create either. Git-only tasks can use a separate sparse
worktree without adopting native source control. Small or tightly coupled tasks can use a full
checkout. Neither mode fetches automatically when an editor opens a missing file.

Follow the [agent source workflow](advanced/agent-source-workflow.md) for safe commands,
dependency expansion, full-tree validation and occasional measured savings reports. Existing
installations receive the updated marked instruction block by rerunning `init-repo`; read its
proposed diff and reload agent instructions. This remains model-followed guidance, not proof that
every agent obeyed it. Hooks still handle coordination only.

### What needs the `agentscm` binary

- **Every agent connected with `client setup`** runs the `agentscm` binary on that machine: its hooks call `agentscm hook <agent> --client-connection` and its MCP server is the stdio `agentscm client mcp` proxy, both by absolute path. Install it with `curl -fsSL https://agentscm.ai/install.sh | sh` (`npx agentscm` on Windows) or see [install](install.md).
- **Agents set up by `agentscm quickstart`** are the same: quickstart runs `client setup` for them.

If the binary or the hub is missing, the hooks do nothing visible (see below).

The stdio MCP proxy hosts a local hook relay that keeps its own HTTPS pool, without another
daemon. See [hook transport](hub.md#agent-sessions-mcp-and-hook-endpoints) for matching rules,
direct fallback, deadlines and fail-open limits.

### Optional Claude Code change capture

The experimental [change-capture adapter](change-capture.md) is separate from the coordination
hooks written by `init-repo` or quickstart. On Unix, after a checkout has a saved write-capable
`agentscm client connect` binding, an operator can run `agentscm change-capture configure` once to
add marked project-local Claude hooks while preserving unrelated entries. Each hook resolves the
session's current authorized Work and generation before it associates an event or action.

Whether conversation bodies leave the machine is a Hub setting, **Share agent conversations**, not a
per-checkout switch. It is on by default on a new Hub (a Hub that already had people when the
default became on keeps it off). While it is on and the person has not opted out, every connected
checkout follows it without `configure`: the plugin hook creates a binding that follows the Hub and
captures in `shared-conversation` mode, uploading best-effort-redacted conversation bodies. While it
is off, capture sends only bounded typed facts and artifact identities (`metadata-only`), and
conversation/tool bodies, captured source bytes and command output stay in the operator's private
local spool. See [sharing conversations with the Hub](change-capture.md#sharing-conversations-with-the-hub). Ordinary shell success is an execution outcome, not a passing
verification. The local client reports pass/fail only for an exact configured verification recipe
match; the Hub stores that as caller asserted and does not validate it against an independent recipe
registry.

A Codex session is captured through the plugin's hook, with no `configure` step, as far as Codex's
hooks expose it: prompts, tool starts and finishes, the last assistant message of each turn and
each model request's token usage ([Codex adapter](change-capture.md#codex-adapter)). For that the
Codex plugin also registers `UserPromptSubmit`, `PostModelRequest`, `PreCompact`, `SubagentStart`
and `SubagentStop`, which only change capture reads and which never reach the Hub. Codex runs these
new entries only after you trust them in `/hooks`. Cursor, Copilot and Gemini CLI sessions are not
captured.

## What `agentscm hook` does

`agentscm hook <claude|codex|cursor|copilot|generic> [--hub-url URL]` reads the agent's hook JSON on standard input, sends it unchanged to `POST /v1/hub/hook/<agent>` with the token as a bearer header (for an edit, the JSON includes the edit's contents; the hub keeps only [the few fields it needs](hub.md#data-the-hub-stores)), and prints the hub's reply, which is already in the agent's own hook output format. A Codex payload is first reduced to the fields coordination needs.

The hooks written by `client setup` run `agentscm hook <agent> --client-connection` instead (for `claude`, `codex`, `cursor`, `copilot` or `gemini`). That mode takes the hub, repository and token only from the checkout's saved connection, makes edited paths repository-relative before sending, sends only the fields coordination needs, and refuses `--hub-url` and `--repo`. The token, hub URL, `--repo` and `X-Agentscm-Root` details below apply only without it.

- The token comes from `AGENTSCM_HUB_TOKEN`, else the file named by `AGENTSCM_HUB_TOKEN_FILE`, else `hub.json`. It is never a command-line argument.
- The hub URL comes from `AGENTSCM_HUB_URL`, else `--hub-url`, else `hub.json`. A token stored in `hub.json` is only ever sent to the hub that file names, so a `--hub-url` in a hook command cannot redirect it; to use a different hub, set `AGENTSCM_HUB_TOKEN`.
- `--repo OWNER/NAME` adds `?repo=` to the hook URL. If the token belongs to another repository the hub answers "coordination unknown (This token is for another repository; ...)" and records nothing, which catches one `AGENTSCM_HUB_TOKEN` reused across repositories.
- It sends the Git root of the agent's working directory as `X-Agentscm-Root` so the hub can make edited paths repository-relative.
- It gives up after 3 seconds.
- `AGENTSCM_HUB_TOKEN` is sent to whatever hub URL the command carries, because you set it for this purpose. AgentSCM no longer commits hook configuration; if you commit a hook command by hand, treat a change to its `--hub-url` like a change to your CI secrets: review it.
- It prints only an allowlist of the hub's reply: context and message fields, Cursor's `permission` (`allow`, or `deny` with a non-empty `agent_message`) and one kind of permission decision, a `deny` with a non-empty reason, each refusal only for a pre-tool event. The Hub alone decides when an edit is refused: `WORK_UNDECLARED` once per MCP-connected session on an unheld file, and `EDIT_UNLINKED` and checkout conflicts on every retry until a start or checkpoint changes the session's Work. Another agent's live or stale hold is never refused (it carries a one-time advisory note instead). It drops everything else (`ask`, `allow`, `defer`, a deny without a reason, `continue`, `decision`, `stopReason`, updated or modified inputs and tool output), so a wrong reply cannot stop the agent or approve or rewrite its call. A Hub that sends a holding refusal can keep refusing that one edit; the hub is trusted (see [Limits](#limits)).

### Tool hooks and in-flight call tracking

Work reservations have no leases and never lapse on their own: overlapping starts, checkpoints and edits pass through with one-time advisory notes, and a reservation stays until the lead finishes, pauses (`agentscm_done`), releases or changes scope, or the Hub observes its pull request merge or abandons Work quiet for 7 days. Tool hooks still observe shell calls and recognized delegated or blocking wait calls so shared status and [shell-call observation](#shell-call-observation) stay accurate while a long call runs (up to 60 minutes from the first outstanding call; a crash that loses its end cannot extend that cap).

| Agent | What tool hooks report | Not covered |
| --- | --- | --- |
| Claude Code | every tool call (`PreToolUse` and `PostToolUse` for all tools), prompts, session start, edit checks; `Bash`, `Agent` and `Task` calls while they run | non-shell tool calls without an observed end |
| Codex CLI | `PreToolUse` and `PostToolUse` for shell, `apply_patch`, MCP and local tools; shell and recognized blocking wait calls while they run | hosted tools such as web search; native wait-hook delivery is not live-qualified |
| Copilot | `preToolUse` and `postToolUse` for all tools; shell calls while they run | non-shell long tool calls |
| Grok Build (Cursor) | `preToolUse` and `postToolUse` for all tools (an edit's `preToolUse` may refuse it; its notes come on `postToolUse`) | time inside a tool call: `preToolUse` starts no in-flight window |
| Gemini CLI | `BeforeTool` and `AfterTool` for all tools; `run_shell_command` while it runs | non-shell long tool calls |
| Factory Droid, Qwen Code, Junie CLI, Crush, Grok Build (terminal), Antigravity | `PreToolUse` and `PostToolUse` for all tools; their shell tool (`Execute`, `run_shell_command`, `Bash`, `bash`, `run_terminal_command`, `run_command`) while it runs | non-shell long tool calls |
| An agent with MCP only | named MCP session calls and checkpoints | everything between them |

Recognized delegated and blocking wait tool names are `Agent`, `Task`, `wait`, `functions.wait`, `wait_agent` and `collaboration.wait_agent` (case insensitive). These are exact supplied tool-event spellings, covered by synthetic decoder tests; the Codex wait spellings have not been qualified through live native hooks. Unknown tool names remain ordinary activity ticks. Instant spawn calls and background launches do not establish the child's lifetime: in-flight tracking lasts only for the observed call. For Grok Build (Cursor), an edit's `preToolUse` can only refuse it and its notes arrive on `postToolUse`; another tool's `preToolUse` is an activity tick without an in-flight call start.

### Shell-call observation

For Claude Code (`Bash`) and Codex, the hook client also watches the working tree around each shell tool call. Codex is covered through the shell tool names AgentSCM recognises (`Bash`, as the tests use it, and for example `shell`, `exec_command`, `local_shell`); the real Codex shell tool name has not been verified against a live Codex session. On `PreToolUse` the client takes a snapshot of the checkout's changed and untracked files (Git status plus file size and modification time) within 700 ms and keeps it in a private store under the AgentSCM config directory. On `PostToolUse` or `PostToolUseFailure` it takes a second snapshot and compares them within 1000 ms. Both stop at least one second before the hook's own deadline so the Hub call still fits. It sends the Hub the changed paths (at most 200, with `truncated` set when there were more), or an unknown outcome with a reason: `missing_snapshot`, `pre_snapshot_failed`, `invalid_snapshot`, `git_failed`, `no_tool_use_id`, `background` (the call runs in the background) or `local_error` (the client could not find its config directory or the session id, or its snapshot task failed). A call that changed nothing sends nothing. No command text or output is sent for this. Files ignored by the user's global Git excludes file (`core.excludesFile`, else `$XDG_CONFIG_HOME/git/ignore` or `~/.config/git/ignore`) are not listed; the client reads that setting with the user's own Git. If Git cannot answer in time, fails, or the value is not an absolute UTF-8 path, the snapshot fails (`pre_snapshot_failed` on the call's end) rather than listing files the user keeps out of Git; a setting Git reports as unset, or a file that does not exist, is not a failure. A snapshot too large to store is also `pre_snapshot_failed`, and a missing store on the call's end is `local_error`.
The store keeps at most 64 snapshots of at most 1 MiB each (64 MiB at worst) and drops one whose call never ended after one hour.

When the Hub does not report a shell call's end, the client itself adds a line to the agent's context, so a one-time "coordination unknown" note does not hide what the call changed:

- The Hub call failed (it could not be reached, refused the call, or sent an unusable reply): the line names the changed paths the client saw, or says it could not observe them and could not report to the Hub. It is added on every such call.
- The Hub answered but its reply carries no context for an observation (an older Hub, see the limits below): the line says the Hub did not acknowledge the observation.
- The hook's own deadline passed before the client finished observing: the line says the hook ran out of time.

What the Hub does with it:

- Changed paths are treated as an edit that has already happened, like Cursor's post-edit check. The Hub records the first 50 as this session's file intents, names another agent who holds them, delivers its inbox, and adds a note to the model saying which files changed during the call. It never refuses, because nothing can be prevented any more. With no Work for the session, the note asks for `agentscm_start` each time (a subagent is told to ask the session that started it). The exceptions: when a changed path lies outside the scope of the session's Work, or when the Hub rejects the announcement as invalid, the Hub answers and returns before announcing, so no intents are recorded and no holder is named.
- An unknown outcome adds a line asking the agent to call `agentscm_check` with the paths if the call changed files. For `background` it says the call continues in the background, so its later changes are not observed.
- A path the client lists that the Hub cannot hold (for example one containing `*`) is dropped and the observation is marked truncated; if none is left it is unknown (`invalid`).
- It does not count as native edit-hook verification in [setup status](hub.md): only a file-edit tool call does.

Limits:

- It reports changes seen during the call, not who made them. Another process, agent or editor may have changed the same files. A commit made during the call counts as a change, but a branch switch, pull or merge does not: when `HEAD` moves, only the paths of non-merge commits committed after the call began are reported (so a rebase reports the commits it replays), and files left uncommitted still are.
- The comparison uses size and modification time, so a rewrite that keeps the same size within the filesystem's timestamp resolution can be missed.
- Only the connected checkout is watched. Other checkouts, worktrees and paths outside it are not.
- An untracked nested Git repository or linked worktree inside the checkout counts as one entry (reported as its directory); changes inside it, and inside a submodule, are not observed.
- A Claude Code `Bash` call with `run_in_background` is reported as unknown (`background`): its post-call event fires at launch, so nothing is compared. A Codex long-running exec session may have the same limit (unverified).
- A file name that is not UTF-8 or contains a control character makes the whole snapshot fail, so the call's outcome is unknown. A single entry that vanishes while the snapshot runs does not: it is recorded without size or time.
- It runs only on the `--client-connection` route, on Unix. The older `--hub-url` hook route and non-Unix hosts send nothing, and Cursor, Copilot and Gemini CLI are not covered.
- If the snapshot cannot be taken in time, or the checkout has more than 2,000 changed paths or more than 4 MiB of Git status output, the shell call still runs and the outcome is unknown, never "no change".
- An older Hub does not handle observations: it answers a shell call's end with an empty reply and ignores `observed`, so it records no intents. The client notices the missing context and says locally that the Hub did not acknowledge the observation.
- It is observation after the fact. To avoid a collision, call `agentscm_check` with the paths before changing files through a shell.

### Waiting for you in its session

**Disabled by default:** `session_waiting` status actions and Slack wait delivery are off by default.

When an agent stops to wait for its person, it makes no tool calls, which otherwise looks the same as a crash. Where the host reports the moment, the hook tells the Hub that the session is waiting and why: a **permission** prompt, a **question** (a choice, or a form an MCP server opened) or the **end of its turn**. The wait is a `session_waiting` action in that person's shared status (Needs you, `agentscm work status`), never anyone else's. With the wait, the hook sends a short excerpt of what it asks, so the person can see what their agent needs without opening the session. That is the end of the agent's last message when its turn ends, the questions it asks, or what a permission prompt is for: the host's own description of the call where it gives one, and a shell's command, or for an edit the files it names and never what it writes. A command is cut where it feeds a here-document or a patch to a program, and an MCP tool's arguments are not read. The excerpt is one line of at most 400 characters: the end of a message, where a closing question sits, and the start of what a prompt is for. Recognizable secrets are redacted on the machine first; that redaction is best effort. The Hub keeps the excerpt in memory with the wait, quotes it in the action's text, and shows it only to that session's person. A stop that background work will resume sends none. The end of a turn is a wait only when the agent's last message may ask for something, or when that is not known. The hook judges the whole message on the person's machine and sends only its answer (`asked_nothing`): the message asked nothing when it is English prose or only identifiers (an id, a path, a number) and its last paragraph asks nothing: no sentence that closes with a question mark, no offer or request in so many words ("shall I", "do you want", "let me know", "I need your") and no sentence that opens with "which" or with a request to the person ("Approve…", "Reply with…", "Tell me…"). A report of what was done asks nothing, even when it says it waits on CI or a merge, names the owner or is blocked, such as "Checkpoint recorded (state blocked)." or "Waiting for CI; I will merge it once the checks pass." Anything else is shown, including an empty message, another language and a message too short to read. A turn that asked nothing is read, not answered, so it is listed for nobody and its excerpt is not kept. The one exception: on Claude Code and Codex, a finished turn of Work whose branch a merge left conflicting is sent back once with that note ([conflict with the base](hub.md)). A hook that sends no answer leaves the excerpt to decide, and only when the excerpt is the whole message. The answer is sent where the host's hooks name the last message; where a host reports only that a turn ended, that turn's end is shown. The table says which is which. Except for a Claude Code permission prompt and a Codex approval request ([below](#answer-a-permission-prompt-from-the-hub)), the hook never answers the prompt, the person's prompts, the transcript and tool input beyond that excerpt are not sent, and the person answers in the session itself.

| Agent | Permission | Question | End of turn | What the excerpt holds | What it cannot tell |
| --- | --- | --- | --- | --- | --- |
| Claude Code | `Notification` `permission_prompt`, `PermissionRequest` | `AskUserQuestion` (`PreToolUse`), `Notification` `elicitation_dialog`, `elicitation_url_dialog`, `agent_needs_input` | `Stop` (not while background tasks run), `Notification` `idle_prompt` | What the prompt is for; the questions; the end of the last message, judged | whether a subagent asked, unless its hook names the subagent |
| Codex | `PermissionRequest` | `request_user_input` (`PreToolUse`), and native async question snapshots from the connected local MCP process | `Stop` | What the approval request is for; synchronous questions; the end of the last message (`last_assistant_message`), judged. Async polling sends question identities and times, without question or answer text | a question asked in plain text, except by how its turn ends |
| Copilot CLI | `notification` `permission_prompt` | `notification` `elicitation_dialog` | `agentStop`, `notification` `agent_idle` | The notification's own `message` for a prompt or a question. None for the end of a turn: `agentStop` names only a transcript file, which the hook does not read | a turn that ends with a question from one that finished |
| Grok Build (Cursor) | none | none | `stop` | The end of the turn's last reply, judged, where Cursor runs `afterAgentResponse`: the hook keeps it on the machine until `stop` and sends nothing before. None where Cursor does not run that hook | permission waits: Cursor reports none; a turn's end where `afterAgentResponse` does not run |
| Gemini CLI | `Notification` `ToolPermission` | none | `AfterAgent` | The command, the file (its path inside the session's folder, else its name) or the MCP tool of the prompt, from the notification's `details`, else its `message`; the end of `prompt_response`, judged | a question asked through `ask_user`: its details name only the tool |
| Factory Droid, Qwen Code | `Notification` `permission_prompt` | `Notification` `elicitation_dialog` (Droid) | `Stop`, `Notification` `idle_prompt` | The notification's own `message`; the end of `last_assistant_message`, judged, where the payload has one | a turn's end where `Stop` names no last message |
| Junie CLI, Crush | none (setup does not install their permission hooks) | none | `Stop`; `TurnEnd` for Crush | The end of `last_assistant_message`, judged | permission waits |
| Grok Build (terminal) | `Notification` `permission_prompt` | none | `Stop` | The notification's own `message`; the end of `lastAssistantMessage`, judged | grok documents `idle_prompt`, `permission_prompt` and `task_complete`; none was seen in a live run |
| Antigravity | none | none | `Stop` | Nothing: its `Stop` payload documents no last message | permission waits; what the turn ended on |
| Others | `agentscm hook generic` with `{"event": "waiting", "reason": "permission"\|"question"\|"idle", "agent", "session", "asks"?, "asked_nothing"?}` | | | `asks`, as the caller cut it; `asked_nothing: true` with `idle` says the turn asked nothing | |

The Cursor, Copilot CLI, Gemini CLI, Factory Droid, Qwen Code, Junie CLI and Crush rows follow the fields their vendors document (read November 2026), the Grok Build (terminal) row its documentation and source (December 2026); none was run against a live session of that tool. Cursor's command-line agent was reported not to run `afterAgentResponse`, so there the end of a turn is shown without an excerpt.

While a session waits for its person, the Work it leads reads as waiting for that person in [shared status](standup.md#shared-actionable-status), not as stale. Everyone who can read the repository sees that it waits and on whom; only that person sees what it asks. A Claude Code session that stops while its own background tasks run waits for nobody, and the Hub notes that stop too, so its Work stays active for up to 60 minutes instead of going quiet. Holds have no liveness lease and stay advisory until the Work is released, completed, abandoned or superseded, its pull request merges, or 7 quiet days pass. So that the task also says what it waits on, an agent records a pause or blocker checkpoint whose `next_action` names it before it stops.

For waits reported by ordinary hooks, the session's next tool call, edit check, prompt, start or end ends the wait. An exception is the end of a turn whose excerpt says what it may ask you: when the session then ends, as some clients do after every turn, the wait stays listed until you answer by resuming that session, you type in it, its agent works again, or 24 hours pass. So does a one-shot run, such as a headless `claude -p`, whose last message may ask something. A permission prompt, a synchronous question, a stop that asks nobody, and the end of a turn with no excerpt (Copilot CLI's `agentStop`, or a Cursor turn whose reply its hook did not see) end with the session. So does any wait of a Claude Code session its person cleared with `/clear`, which goes on as a new session. The hook sends why a session ended only in that case. A tool call by a subagent ends only a wait that subagent asked, or one whose asker the host did not name, so a sibling working in parallel does not end it. A wait is shown only after 60 seconds, so someone at the keyboard never sees one. A permission prompt or question always needs you. The end of a turn needs you only while that session leads unfinished Work (active, blocked or paused), or a session that [started it](#sessions-and-subagents-under-the-session-that-started-them) does, because an open chat whose work is done waits on nobody. Paused counts because a host that stops an idle session and later resumes it ends the session in between, which pauses its Work. The Hub keeps waits in memory, at most 256 per person; ordinary hook waits expire after 24 hours. When a person's waits are full, room is made from a stop on background work, then from the oldest end of a turn; a permission prompt or a question is never dropped for room. The wait of a session its host named (an ID in UUID form) belongs to its person: any of their agent tokens ends it, and it outlives the token that reported it, which a computer renews about twice a day. A session name a client chose for itself stays with its token. A Hub that is stopped leaves its waits in its store for the process that starts next, without what they ask; that process takes the list once. It restores ordinary waits only when the list is under 10 minutes old; an unresolved explicit async question is restored after a longer orderly shutdown too, until it is 24 hours old. A Hub that died leaves none, and then a session that waits through the restart reads as not known, not as not waiting. So does a session that called in the hour before a stop, had no wait then and has not called since, because what it reported while no Hub ran is missing. Run `agentscm client setup` again (or update the plugin) to install these hooks.

Codex async questions have a separate lifecycle because the agent can keep working while you answer. The connected local MCP process reads the validated native session history and sends complete snapshots of outstanding question identities and times. A native reply that names the same call and question index resolves only that question. The immediate `accepted: true` tool result, later tool calls, turn ends and reconnects do not resolve it. Any message from the person in that session after the question clears it, because a person who types in the session has seen what it asked and hosts such as T3 Code answer with a plain message that quotes the question; Codex's structured reply still clears only the question it names, and a host notification delivered as a user message also clears it. Older snapshots cannot restore an answered question; incomplete or malformed question history cannot clear one. Polling is independent of conversation sharing and sends no question or answer text. An explicit session clear abandons its questions. The same 60-second grace and 256-wait owner limit apply. An explicit async question is listed for at most 24 hours, like other waits, or until a reply from the person or an explicit session clear ends it sooner. A snapshot that still reports a question older than 24 hours does not list it again. The exception is a question whose coverage the Hub does not know (for instance after the source became unavailable or a clear marker could not be read): it is not listed as an ask, and is never turned into a silent clear. Status reads as incomplete (unknown) until a snapshot or clear establishes its state. This path has synthetic native-history and local Hub integration tests; those tests do not establish live desktop notification delivery.

#### Answer a permission prompt from the Hub

For a Claude Code permission prompt, the plugin's `PermissionRequest` hook also offers the prompt to the Hub. The person who owns that session's agent token can then answer it through the Hub's browser-session routes or a [connected app](hub.md#connected-apps) they approved, away from the computer the session runs on, with the choices the session gives them: allow it once, allow it with one of the session's own "do not ask again" choices, or deny it, with a reason if they type one. A question the agent asks (`AskUserQuestion`) is offered the same way and answered with its options or with typed text. The prompt stays usable in the session the whole time, and the first answer wins. Opt in with `AGENTSCM_REMOTE_ANSWERS=1` during transition.

A Codex approval request is offered too, with what Codex's hook can return: allow it once, or deny it, with a reason if they type one. Codex has no "do not ask again" choice for a hook to give. Its question alerts must be answered in the native session; the Hub cannot submit those answers. [Codex shows its own prompt only after the hook returns](#a-codex-approval-request), so it can be answered from the Hub only while nobody is at the computer; otherwise the Hub lists it as answered at the computer.

Beyond the wait itself, the hook sends the tool's name, what the request is for, and a salted hash of the tool input. What the request is for is one of these, at most 20,000 characters:

- a shell command, in full
- an edit's file path, never its content; for a Codex patch, what it does to which files (`Update File: src/a.rs`), one per line
- a fetch's address, without its query, fragment or sign-in part
- any other tool's whole input, as indented JSON: a subagent's start and an MCP server's tools included

So that the page can say what is asked and by which session, the hook also sends one line that says what the call does (for example "use start session (ccd_session): Fix the login") and the name of the checkout folder the session runs in. The line is a label beside the request, never a replacement for it.

Recognizable secrets are redacted on the machine first, with the same best-effort redaction as the excerpt above. The Hub keeps these in memory only, for at most 12 hours. A Hub restart loses them, and the hook then offers its prompt again. It never stores, logs or notifies them, and it shows them only to the token's owner, signed in on the web page or through a connected app they approved; an app sees only the requests in repositories the forge says that person can read now. The list of requests is where that person answers, so a request is on it as soon as the host confirms its prompt is on screen, a few seconds after it opens; the 60 seconds hold back only the notice in their status.

- **Only a prompt a person can see is offered.** A request is offered after the host's own `permission_prompt` notification confirms the prompt is on screen. A run with nobody at a dialog sends none, so it is never offered: its hook gives up after 20 seconds and the host decides as before.
- **The person may allow a request that is not shown in full.** The request is their own agent's, so the Hub accepts their allow whatever it shows, as the dialog in the session would. The list says exactly what is missing, in `missing`, so the page can say it beside Allow:
  - `cut_from`: how many characters the request had before it was cut to 20,000;
  - `redacted`: how many secrets were replaced on the machine;
  - `dropped`: how many characters that do not show the Hub removed (control, zero-width, direction or tag characters; a tag character can spell words the tool receives and nobody sees);
  - `unshown`: the parts of the request that are not shown, by name: at most 16 names of at most 64 characters, with secrets redacted, the last one "and N more" when there are more. For a shell command these are its settings other than the command, its description, its timeout and its background flag (for example `dangerouslyDisableSandbox`). For a file read, a search or a fetch they are its settings other than the path, pattern, query or address shown (for a fetch, its `prompt`), and the parts of the address that were left out. When nothing of a request can be shown, the one name is "the request's input".

  An allow of such a request approves what is not shown too. A person who wants to read all of it answers in the session.
- **The session's own choices.** Claude Code hands the hook the changes it suggests for this prompt, such as a rule so it does not ask again. The hook offers the kinds it can describe and says exactly what each one saves and where: `the rule Bash(npm test), in this checkout's local settings (.claude/settings.local.json)`, `access to /work/acme, for this session only`, `accept edits mode, for this session only`. The place is the one the host named: this session, the checkout's local settings, the project's shared settings or the person's user settings. These are the host's suggestions, not always the options the dialog shows: for `python3 -c "print(1)"` the dialog offered "don't ask again for: python3*" and the hook was handed a rule for that exact command. A suggestion of another kind (a rule that denies, another mode) is not offered.
- **A typed reason, and a typed answer.** With a deny the person may type up to 2,000 characters for the agent, which then reads "Denied from the AgentSCM Hub by its person, who says: …". A question is answered per question with one of its options (several where the question allows it) or with typed text of the same length, which the host takes like its own "Other" answer. A question cannot be allowed without answers.
- **What the Hub can and cannot send.** The hook prints a decision only for a reply that names its own request and input hash. A choice and an option arrive as positions: the rule that is saved is the host's own suggestion as the hook received it, and an answer's label is the host's own. The Hub cannot change the command, add input, name a rule the host did not suggest or pick an option that is not there. The one text of the Hub's that reaches the model is what the person typed, cleaned of control characters on the Hub and again in the hook. Without a typed reason the model reads only "Denied from the AgentSCM Hub by its person."
- **Failures leave the prompt to the session.** An older Hub, a Hub restart or an answer that does not fit the prompt produce no decision. A network error, a sleeping computer or a Hub that is being replaced does not end the offer: the hook keeps trying for its 12 hours, and a request whose hook was quiet for a minute is offered again when the hook is heard again.
- **The request ends when the session moves on**: the prompt is answered in the session, or the session makes its next tool call, takes a prompt, or ends.
- **A subagent's prompt is offered where its dialog is on screen meanwhile.** Started by an app (the desktop app, or anything built on the Agent SDK), Claude Code asks the app for permission as the hook starts, also for a subagent, so the prompt is offered like any other and the list marks it `subagent`. In a terminal it shows a subagent's dialog only after the hook returns: waiting there would hide the prompt from the person at the keyboard, so it is not offered. The hook tells the two apart by the `CLAUDE_CODE_ENTRYPOINT` the host sets (`cli` in a terminal). A form an MCP server opens is not offered.
- **One Hub process.** A Hub that runs as several processes behind one address answers a request only on the process that holds it. On another process the request reads as ended.

##### A Codex approval request

Codex runs its `PermissionRequest` hook when it is about to ask for approval, and waits for the hook before it shows its own prompt. A hook that waited for the Hub would hide the prompt from a person at the keyboard, so the hook holds the request for the Hub only while nobody is at the computer:

- **Away means no input on the whole machine for a minute, which only macOS can say.** That is the keyboard and pointer of the whole machine (`ioreg`'s `HIDIdleTime`). A key read in the last minute from the terminal the hook runs under (as `w` counts idle time) also counts as someone there, but a quiet terminal alone never counts as away: its person may be in another window. On Linux, Windows and anywhere else the machine's idle time cannot be read, presence is not known, which is never taken as away, so a request there is never held.
- **Otherwise it is listed, not held.** With input in the last minute, where presence is not known, and always for a subagent's request (by its `agent_id`, or its `agent_type` alone), the hook offers the request and takes it back at once, and Codex shows its prompt. The Hub lists it, with what it asks, as `on_computer`: answered in the session, and refused from the Hub.
- **A touch takes it back.** While it holds a request the hook looks again every 2 seconds, also while it waits to try the Hub again. When someone is at the computer, or presence can no longer be read, it tells the Hub (`release`), prints no decision, and Codex shows its prompt. Moving the mouse is enough; a key pressed then may land in the prompt as it opens. An answer the person gave on the Hub before that still counts.
- **A Hub that cannot be reached gets nothing held.** Nobody could answer there, so when a poll fails in transit or the Hub is busy or being replaced, the hook gives the prompt back at once.
- **It ends before Codex's limit.** The plugin gives the hook Codex's default 600 seconds and states that limit in the hook's command (`--hold-limit 600`); a hook run by an entry without it never holds a request. The hook stops polling at 560 seconds and gives the prompt back by 570, answered or not. From then on it is answered at the computer. If the hook is stopped anyway, or prints nothing, Codex shows its own prompt, and a held request whose hook was quiet for a minute is listed as `on_computer`, as if it had been given back.
- **Trust the changed hook.** A new plugin entry is a changed hook to Codex, which runs it only after the person trusts it again in `/hooks`. Until then Codex runs none of the plugin's `PermissionRequest` hook, so its wait is not shown on the Hub either.
- **The list says so.** The request is registered as `held`, is pending at once (there is no notice of a prompt on screen to wait for), and its list item has `on_screen: false` while the Hub offers it. Once the hook takes it back, the item stays listed with `state` `on_computer`, `on_screen: true` and `allowable: false` for as long as the session waits at that prompt, and an answer to it is refused with 409 `on_computer`.
- **What the answer is.** Allow prints Codex's `decision.behavior` `allow`; deny prints `deny` with the same message as for Claude Code. Codex ignores a hook's allow where its own rules require a person, and then shows its prompt.
- **An older Hub** that does not know `held` refuses the registration, and the hook leaves the prompt to Codex: such a Hub would wait for a notice that never comes.

This lets the Hub that a checkout is connected to approve a tool call at the moment the agent asks for it. It is off by default during transition; set `AGENTSCM_REMOTE_ANSWERS=1` in the environment Claude Code or Codex runs in to opt in.

The hook uses two routes with its agent token, and the web page two with the person's web sign-in. A connected app uses the same two with its credential; a computer credential and an agent token, read-only or not, get 401 there:

| Route | Body and reply |
| --- | --- |
| `POST /v1/hub/permission/register?repo=owner/name` | `{"session", "agent_id"?, "tool", "summary"?, "folder"?, "display", "missing"?, "content_hidden"?, "input_hash", "takes_reason"?, "choices"?, "questions"?, "held"?, "again"?}`, where `missing` is `{"cut_from"?, "redacted"?, "unshown"?}` with at most 16 names. An older hook sends `complete` in its place; unless that is true, the list names one unshown part that says the hook did not state what is missing. `takes_reason` says the hook passes on a typed reason. `choices` is at most 8 of `{"label", "saves"}`, and `questions` at most 4 of `{"question", "header"?, "options": [{"label", "description"?}], "multiple"?}` with 1 to 8 options; each text is kept as one line of at most 500 characters. A registration with `questions` needs the session's question wait, any other its permission wait. `held` says the host shows its own prompt only after the hook returns: the request is `pending` at once. Replies `{"request_id", "input_hash", "state"}` with `state` `unconfirmed` or `pending`. 409 `request_conflict` with `reason` `not_waiting` when that session has no such wait. A request's id is made from its wait, the hash and what it offers, so the same prompt registered again is the same request. `again` is the id a hook holds when a poll of it was answered 404, which is what a Hub that restarted answers: the prompt is then taken only as that request, with `not_waiting` when the session no longer waits at it, and it is pending at once when the host's notice for that wait is on record. 429 `rate_limited` past 1,024 requests for the Hub; a session has one open request, and no request is ended to make room. |
| `POST /v1/hub/permission/poll?repo=owner/name` | `{"request_id", "input_hash", "wait_seconds", "release"?}`, held for up to `wait_seconds` (0 to 25) until the state changes. With `release` true the hook takes its prompt back to the session instead: an open request ends and is listed as `on_computer`, and the reply is its last state, so an answer given first still arrives. Replies `{"request_id", "input_hash", "state", "decision"}`: `state` is `unconfirmed`, `pending`, `answered` or `ended`, and `decision` is `allow`, `deny` or null. An answered reply also has what the person sent with the decision, when they sent something: `reason` (text) with a deny; with an allow `choice` (a position in the registration's `choices`) or `answers` (one per question, each `{"options": [positions]}` or `{"text"}`). A poll is the hook being heard: it also wakes a request that was asleep because its hook had been quiet. A poll with the request's hash under another agent token of the same person and repository moves the request to that token, which is how the hook goes on after its computer renewed the token (the old one answers 401). An unknown id, another person's request and a wrong hash are all 404. |
| `GET /v1/hub/session/permissions?repository=owner/name` | `repository` is optional: without it the list holds the person's requests in every repository. `{"requests": [{"item_id", "request_id", "repository", "tool", "summary", "folder", "display", "allowable", "missing", "complete", "content_hidden", "subagent", "on_screen", "deny_reason", "choices", "questions", "since", "state", "decision"}]}`: the person's own confirmed requests there, oldest first, with `state` `pending`, `answered` or `on_computer` (its hook took the prompt back to the session, which is where it is answered); for a connected app, only those in repositories the forge says the person can read now (the answer is kept for 90 seconds). A repository the forge could not confirm in time is left out of an app's list, and the reply then has `"unchecked"`, how many were left out. `repository` is the current `owner/name` of the repository the request's agent token is for. `item_id` is the id of the wait's `session_waiting` action (`waiting:permission:…`, or `waiting:question:…` for a question), which lists the Work that session leads. `deny_reason` says a reason typed with a deny reaches the agent. `choices` is `[{"id", "label", "saves"}]` and `questions` as registered; both are empty when there are none. `allowable` is true for every `pending` request: this Hub accepts an allow for it (a Hub without the field refuses one unless `complete`); it is false for an `on_computer` request, which takes no answer. `on_screen` is false for a `held` request while the Hub offers it: the session's own prompt does not show at its computer meanwhile. `missing` is `{"cut_from", "redacted", "dropped", "unshown"}` as described above; `cut_from` is null when nothing was cut. `complete` is true when nothing is missing and the `display` is at most 4,000 characters, for a page that shows no more than that and offers Allow only then. `summary` and `folder` are null when the hook sent none. |
| `POST /v1/hub/session/permissions/answer` | `{"repository", "request_id", "decision", "reason"?, "choice"?, "answers"?}` with `allow` or `deny`, and the page's CSRF token on the web sign-in. `reason` goes with a deny (1 to 2,000 characters, on a request with `deny_reason`); `choice` is the `id` of one of the request's choices and goes with an allow; `answers` goes with the allow of a question, one per question in order, each `{"options": [positions]}` (one position unless the question is `multiple`, none twice) or `{"text"}` (1 to 2,000 characters). Replies `{"state": "answered", "decision"}`; the same decision again is accepted. 400 `invalid_request` when what was sent does not fit the decision or the request (a question allowed without answers, a choice that is not offered), 403 `not_your_agent`, 409 `request_conflict` with `reason` `already_answered`, `answered_in_session`, `on_computer` (its hook took the prompt back to the session) or `ended`. |

### Sessions and subagents under the session that started them

An agent often works through others: a session starts further sessions, and each runs subagents. The Hub records both, so that a page can list them under the session they belong to and show a person an ask from any of them. Nothing is inferred from timing or from names.

**One name per session.** Wherever the Hub returns a session's `key`, which differs per repository, it also returns a `name`: the first 16 hex characters of the SHA-256 of `agentscm.hub.session-name.v1`, the owner's id and the session ID, joined by NUL bytes. It is the same in every repository of that person, so a session connected to several is counted once, and it does not give the ID back. Only a session ID in UUID form, which is what the hosts' hooks report, gets a name. A name a client chose for itself (`default`, `main`) gets none, because the same word in two repositories can be two unrelated sessions. Such a session, which includes one whose hooks were bound to `default` after a start that named no session, cannot be named in `started_by`, and its subagents read as not known. The name is `name` on a session of the activity read and on an intent's `session`, `session_name` on the parties of a handoff, and `session.name` on a `session_waiting` action.

**Who started a session.** Claude Code tells a session's hooks nothing about the session that started it, so the link is declared: a session that another one started passes that session's ID to `agentscm_start` as `started_by`, as the required rules say. The Hub records it for the person, not for one repository, and keeps it for 30 days, at most 4,096 records per person. It takes the link only when both IDs are native session IDs, the starting session is one of the same person's that this Hub knows (it called the Hub or leads Work), and the link makes no loop. A link the Hub does not take never refuses the start: the start goes on, and its reply says in one line why the link was not recorded. Other hosts were not checked for a signal of their own.

**Subagents.** Claude Code names a subagent on its hook calls (`agent_id`, `agent_type`) and reports `SubagentStart` and `SubagentStop`. From these the Hub keeps, per session, each subagent's type, when it started, when it was last seen, and whether it runs, waits for the person or ended. What the subagent was started to do comes from the result of the `Agent` call that started it: the hook client sends that call's short description as one line of at most 120 characters, with recognizable secrets redacted on the machine first. A subagent started in the background has its description at once; one that runs in the foreground only when it ends. The subagent's prompt and its reply are never sent. Type and description are shown only to the session's own person; anyone else who may see the session sees that it has subagents and their state. A subagent's start and stop renew no hold and end no wait, because the host can also report the stop of an agent it runs for itself right after a turn ends. This was checked against the hook input of Claude Code 2.1.322 in November 2026, with one subagent in the foreground and one in the background: the `Agent` call's result names the subagent by the `agent_id` its hook calls carry, a background start's result arrives with its `SubagentStart`, and a foreground one's after its `SubagentStop`.

The roster is in memory like the waits: at most 32 subagents per session and 128 sessions per agent token, an ended one stays listed for 20 minutes, and a running one that made no call for 60 minutes is dropped. After a Hub restart a session's subagents read as not known (`null`), not as none, until one of them calls or an hour passes.

The [activity read](hub.md#intents-and-notices) carries all of it: each session has `name`, `started_by` (the name of the session that started it, or null) and `subagents` (null when not known, else `[{"state", "started_at", "seen_at", "type", "does"}]` with `state` one of `running`, `waiting` or `ended`). The reader's own sessions that are no longer live but started another session, or wait for the reader, are listed apart as `quiet_sessions`, so that a session still has the row of the one that started it. Each session also has `session`, the session as Work replies name it to that reader: its ID for the reader's own session and its `key` for anyone else's. A page matches it to a task's `lead_session` to say which session is on which task, and guesses nothing from the agent token, which several sessions on one computer share.

**Waits.** The end of a started session's turn needs its person while any session of the chain that started it leads unfinished Work, in any repository of that person. An orchestrating session leads the Work; the sessions it starts often lead none, and their closing question is still the person's to answer. The `session_waiting` action carries `session: {"name", "started_by"}`, where `started_by` is the name of the first session of that chain, and its text names the task of the nearest session of the chain that leads one in that repository.

### Hooks fail open

The command always exits 0. If anything goes wrong (no hub configured, no token, the hub is unreachable or slow, it rejects the token, or it sends something unusable) it prints the agent's valid "no information" reply, which for most events is `{}` and for a few events is a one-line `AgentSCM: coordination unknown (<reason>; <recovery>; ref cor_...)` note (no `ref` when the hub was unreachable), given once per agent session and failure code (a marker file under `~/.config/agentscm/hook-notes/`, removed after 2 days); a hub that was asked and did not answer in the hook's budget is reported as a request timeout (`hub <origin> did not answer within N ms (M ms went to local checks first)`), never as unreachable, which is kept for connection failures; a budget used up by local checks before the hub was asked says `local checks took the hook's N ms before the Hub was asked`; a session start, resume or replay always repeats it, and other later failures of the same kind print the no-op reply, which the note says. With `--hub-url`, the hook sends the agent's own paths and the checkout root beside them; an edit it cannot file under its real place in that checkout (a path through an in-repository symlink, a worktree nested in the checkout, a `cwd` outside it) gets `coordination unknown (edit path not matched to the checkout)` on every such edit, never the empty reply. That includes an edit in another checkout the agent works in that is not this repository's. One such path in a multi-file patch makes the whole patch unknown. The fields are described under [Hub errors](api.md#hub-errors). For hooks that fail open, a broken setup does not stop an edit (see the Copilot CLI caveat below). The same holds on the hub side: its hook endpoint answers HTTP 200 in the agent's format even for a bad token.

The cost is that failures are quiet. If warnings never appear, run `agentscm client status` in the repository, or check the token, the URL and that the hub is up.

**Copilot CLI caveat:** Since Copilot CLI v1.0.57, `preToolUse` command hooks fail **closed** if the hook command is missing, crashes, or exits with any non-timeout non-zero code (only timeouts and HTTP hooks fail open). Host-enforced hook timeouts fail open on Copilot CLI, and handled Hub outages allow the edit while the `agentscm` binary runs and exits 0 (without an outage note on Copilot CLI `preToolUse`, which has no context field when allowing); a missing binary, crash, or non-timeout non-zero exit denies edits. The Copilot adapter is fixture-tested against documentation and has not yet been live-tested on Copilot CLI 1.0.120.

## Work in your person's other repositories

An agent token belongs to one repository, and every other coordination read is about that repository. `agentscm_work_repositories` (listed by default; agents are told to call it before planning work that may touch what their person's agents are doing in other repositories) and `GET /v1/hub/standup/repositories` read the current unfinished Work in every connected repository on the person's forge host that the token's person can read now. The Hub checks each repository with the forge as the All repositories page does, but asks again on every read instead of using that page's 90-second role cache, because this read returns Work details. A token that asks again within 30 seconds gets its previous answer back (same `checked_at`), so a polling agent cannot spend the forge's rate limit. That reuse means a lost access can be served stale to the same token for up to 30 seconds; any other token sees it at once. Each repository lists at most 10 Work items in brief (title, owner, state, claim status, lead agent and session, next action, the first three scope paths with `scope_count`, and `blocked` and `waiting` flags), and at most 100 in all, with `work_complete` per repository. Another owner's agent labels and session IDs are masked as in every Work read. Repositories the forge could not answer for are counted in `unchecked` and not named, because a name could reveal that a private repository exists. `complete` is true only when every connected repository was checked: none left unchecked and no more than the 200 the Hub checks. The top-level `work_complete` is false when the 100-item cap cut a repository's list. It is a read: it claims nothing and detects no overlap across repositories.

## Limits

- A warning appears before an edit only for edits the agent makes through its file-edit tools. A shell command's file changes are never announced or refused beforehand; for Claude Code and Codex they are [observed afterwards](#shell-call-observation), and for the other wired agents they are not observed at all.
- Claude Code, Codex and Copilot answer before the edit, in the same hook run: overlapping live or stale holds deliver a one-time advisory note without refusing the edit, while `WORK_UNDECLARED`, `EDIT_UNLINKED` and checkout conflicts can refuse the edit. Gemini CLI's `BeforeTool` hook refuses those same conditions (`decision: deny`), and any advisory note before an edit goes to its `systemMessage`. Factory Droid and Qwen Code refuse with `permissionDecision: deny`, Junie CLI, Crush and Grok Build (terminal) with `decision: deny`; a note goes to Qwen Code's `additionalContext`, Junie's `additionalContext`, Crush's `context` and Grok Build (terminal)'s `hookSpecificOutput.additionalContext`, and Droid gets none. The Copilot CLI's `preToolUse` has no field for a non-blocking note, so holds pass through without text (while `WORK_UNDECLARED`, `EDIT_UNLINKED` and checkout conflicts still return `deny`). Grok Build (Cursor) refuses those same conditions on `preToolUse` with `"permission": "deny"`, `agent_message` and `user_message`. Its `preToolUse` has no documented way to carry text to the model while allowing a call, so an allowed edit gets a bare allow, and the one-time notes are kept for its `postToolUse` check just after the write. Where its `preToolUse` input names no file the Hub can read, only the `postToolUse` check runs. Cursor also loads `.claude/settings.json` hooks by default; the inherited Claude hook yields to the native registration. Neither path was live-tested.
- Claude Code's HTTP hook cannot tell the hub where the repository root is (the project directory is not available to HTTP-hook headers), so the hub makes paths relative to the directory the agent was started in. Start Claude Code at the repository root; from a subdirectory its edits are announced under shorter paths and may not match other agents' paths. The command hooks (`agentscm hook`) send the Git root and do not have this limit.
- Codex hooks run only when the project is trusted, and Codex asks the developer to review new or changed hooks in `/hooks` once; changed hooks ask again.
- Claude Code asks each developer to approve the project's MCP server and trust the folder before project hooks run.
- Where the edited file path sits in Cursor, Copilot and Codex payloads is only partly documented; the hub reads the fields that vendor documents and ignores the rest.
- The hub is trusted. Its replies go into each agent's context, and the URL that decides which hub that is sits in hook and MCP config: a hook's `--hub-url` and the MCP server URL. Whoever controls that URL controls the text the agents using the config see, and receives their token and hook payloads. Review changes to those files, and treat the hub as trusted.
- Coverage depends on every agent on the team being wired. An unwired agent is invisible. A pull-request check as a backstop is planned, not built.
- The MCP server finds the hook's session through the process tree, on macOS and Linux only. On Windows, in a host that keeps several conversations in one process, or when the start hook did not run, a hooked agent's call without `session` is left for the Hub to place, as before. An MCP client started from another agent's shell, with no record of its own, gets that outer agent's session. The generic hook (`agentscm hook generic`) records no session.
- A call reaches another repository only through `root`, an absolute `worktree` or absolute paths. A call without them goes to the checkout the session started in, so later calls about Work declared elsewhere must pass `root`.
- Stand-up claims persist across agent sessions, but only reported checkpoints are visible. A stale or unknown claim is a freshness label, not a release. Work holds are advisory for overlapping scopes and do not carry leases; inspect the work and use the explicit takeover, transition or reopen flow instead of assuming it is available.

## Recipes for other agents

These are not generated and not tested here. The shape is always the same:

1. Add `https://<hub>/mcp?repo=owner/name` as a remote (streamable HTTP) MCP server (`POST /mcp`). Authenticate with **OAuth 2.1** (primary for OAuth-capable clients) or a scoped Hub UI token via `Authorization: Bearer <agent token>` (prefer an environment variable over writing a token into a checked-in file), and route repositories with `?repo=owner/name` or `X-AgentSCM-Repo: owner/name`. If you later switch to `agentscm client setup`, remove this remote `agentscm` entry first (`client setup` refuses duplicate `agentscm` entries with the exact file path).
2. Make sure the agent reads `AGENTS.md` (or paste the snippet from it into the agent's own instructions file).
3. If the agent can run a command before edits and wants a JSON answer, `agentscm hook generic` accepts `{"agent", "session", "event", "tool", "paths", "task"}` on standard input. `{"event": "waiting", "reason": "permission"|"question"|"idle"}` reports that the session waits for its person (see [Waiting for you in its session](#waiting-for-you-in-its-session)).

### Any MCP agent

For an agent with an MCP client but no native setup here (Kilo Code, Continue, Goose, Warp, Zed,
Hermes, your own agent loop or a framework agent), run:

```bash
agentscm client setup --agent mcp
```

It connects the checkout like any other setup, writes the coordination skill to
`~/.agents/skills/coordinate-edits/SKILL.md` (with `--checkout-only`, to
`.agents/skills/coordinate-edits/SKILL.md` in the checkout, Git-excluded), and prints the stdio
MCP entry for each common schema: JSON under `mcpServers`, TOML under `[mcp_servers.agentscm]`,
OpenCode (`opencode.json`, `"mcp"`), Amp (`settings.json`, `"amp.mcpServers"`), and VS Code
(`mcp.json`, `"servers"`). Paste the form your agent reads into its own MCP configuration; setup
does not write any agent's configuration file. A skill it generated earlier is upgraded, and one
you edited stops setup before it connects.

The printed entry has no `--root`, so the server serves the checkout the agent starts in. If your
agent starts its MCP servers in another folder, use `--checkout-only`, whose entry names this
checkout with `--root`. `client remove` takes out the checkout's skill; the one
under `~/.agents/skills` stays, since other agents may read it, and is upgraded when you run
`--agent mcp` again.

Such an agent gets advice only: it has no hook, so AgentSCM cannot refuse an edit or see one until
the agent calls `agentscm_check` or another AgentSCM tool.

### Other agents

These agents have no native AgentSCM setup: `client setup` installs no hooks for them, and their
start-up check does not auto-connect a checkout. `client setup --agent mcp` ([Any MCP
agent](#any-mcp-agent)) covers step 1 below. What each documents, as of October 2026:

| Agent | User-level MCP | Start-up hook | Hook input |
| --- | --- | --- | --- |
| Kiro (IDE and `kiro-cli` v3) | `~/.kiro/settings/mcp.json` | `SessionStart` in `~/.kiro/hooks/*.json` | `hook_event_name`, `session_id`, `cwd`, `tool_name`, `tool_input` |
| Cline | `~/.cline/data/settings/cline_mcp_settings.json` (CLI) | `TaskStart` in `~/.cline/hooks/` | `hookName`, `taskId`, `workspaceRoots`; no `cwd` |
| Amp | `~/.config/amp/settings.json` `amp.mcpServers` | `session.start` in a TypeScript plugin, `~/.config/amp/plugins/` | plugin API: `thread.id`, `system.workspaceRoot` |
| opencode | `~/.config/opencode/opencode.json` `mcp` | `session.created` in a plugin, `~/.config/opencode/plugins/` | plugin API: `directory`, `worktree` |
| Windsurf (now Devin Desktop, Cascade) | `~/.config/devin/mcp_config.json` | none; `pre_user_prompt` is the first call | `trajectory_id`, `tool_info` |
| Aider | none | none | none |

None of these sends `agentscm hook generic` input directly. To wire one by hand:

1. Add the user-level MCP server with command `agentscm` and arguments `--no-telemetry client
   mcp`. It uses the saved connection of the checkout it starts in, which `agentscm client
   connect --hub HUB` makes, and of any other connected checkout that a call names
   ([routing](#calls-reach-the-repository-whose-files-they-name)). In a checkout without a
   connection it lists the tools, and a call for that checkout says why it cannot run. When the
   Hub gives no usable answer to `initialize` or `tools/list` (unreachable, an error or a
   rejected token), the server answers them itself, so the host keeps it; each tool call is still
   sent to the Hub and says why it cannot run until the Hub answers, and the first Hub reply
   after that sends `notifications/tools/list_changed` so the host lists the Hub's own tools. A
   host reads the instructions only at `initialize`, so that session keeps the server's own
   shorter instructions until it restarts. A client with no AgentSCM hook gets one session name
   per server process.
2. Add a hook, or plugin, that maps the agent's event to
   `{"event": "start"|"check"|"waiting"|"done", "agent": "NAME", "session": ID, "paths": [...], "cwd": DIR}` (a `waiting` event also carries `"reason"`),
   pipes it to `agentscm hook generic` with `AGENTSCM_HUB_URL` and `AGENTSCM_HUB_TOKEN` set, and
   maps the `{"status", "text"}` answer back to the agent's own output (for example Kiro adds a
   hook's standard output to the context, and Grok Build's terminal app reads `hookSpecificOutput.additionalContext`).
   The generic hook does not use a checkout's saved connection.

Grok Build's terminal app (`grok`) is set up natively; see [what each agent gets](#what-each-agent-gets).

### Report usage to work insights

All supported clients can use the provider-neutral `agentscm_work_usage` tool on the Hub MCP,
including through the local client proxy. The native workspace task MCP is a separate surface and
does not expose Hub work tools. The equivalent universal CLI path is
`agentscm work usage --request FILE|-`. Claude Code, Codex CLI, Gemini CLI, Cursor and Copilot use
the same record. Grok Build's terminal app uses the same MCP tool.

These tools accept structured caller reports. Change capture submits a captured session's request
usage automatically: for Claude Code from the session's own history file, in Claude Code's projects
directory unless the checkout names another history root, and for Codex from its
`PostModelRequest` hook.
Cursor, Copilot and Gemini CLI capture their supported visible hook fields through the same path
([capture coverage](change-capture.md#other-native-hooks)). Cursor and Gemini supply model metadata;
Copilot does not. Automatic token totals are unavailable for these three: Cursor and Copilot expose
no request counts, and Gemini's streamed snapshots lack reliable request identity. They are not
summed or reported as zero. Copilot CLI can also receive a Hub message while idle after its
notification hook starts a waiter; Cursor and Gemini wait for a later supported hook or tool call
([message delivery](agent-messages.md)).
Use `unknown` for an agent, provider or model label the client cannot determine, and omit token or
cost fields that are unavailable. Do not
treat missing values as zero. A `provider_result` basis is still a caller report; the Hub does not
verify it against a provider. See [work insights](work-insights.md) for the record and evidence limits.

`agentscm client reporting on|off|status` controls silent completion observations for a saved
checkout connection; the default is off. Enabled native session-end hooks and Hub MCP completion
calls record only known completion metadata, with usage and cost unknown. After a setting change,
a running MCP proxy stops on its next request without forwarding it; restart it before continuing.
See [completion reporting](work-insights.md#optional-completion-reporting)
for supported calls and coverage limits.

## Workflow lifecycle capability matrix

Matrix version 3, updated 2026-10-22 (see [Verified against](#verified-against)). It records, per client surface, what this repository's code and tests cover for the workflow lifecycle. Only the two CLI rows' Stop cells rest on a run in the real client product; every other cell is fixture-tested, unverified or unsupported.

Cell values:

- **Fixture-tested**: exercised by tests with synthetic payloads or a stub hub built from vendor documentation.
- **Live-qualified**: verified in a real client session, with the mode and version named in the cell. Scope is that mode and version only.
- **Documented, not verified**: the vendor documents the capability, but AgentSCM installs no adapter and nothing was run.
- **Unsupported**: no wiring exists, or the vendor surface cannot do it.
- **Not verified**: not wired or not checked against this surface.

| Surface | MCP participation | Edit coordination | Completion trigger (Stop) | Blocking on completion |
| --- | --- | --- | --- | --- |
| Claude Code CLI | Not verified: no client session was run. The hub tools are covered in the last row | Fixture-tested: pre-edit hook, one-time advisory note on live/stale holds (refusals for undeclared/unlinked/checkout rules) | Live-qualified (print mode, CLI 2.1.304): local `claude-stop`. Fixture-tested: `remote-stop`, `task-stop` | Live-qualified (print mode, CLI 2.1.304): `claude-stop` blocked with the failing test's output, passed after the fix and stopped after 8 blocks. Fixture-tested: `remote-stop`, `task-stop`; at most 8 consecutive continuations; per vendor documentation checked 2026-10-20 the Claude cap resets on tool calls |
| Claude Code desktop/IDE | Not verified: MCP config is the CLI's | Not verified: hook support in these surfaces is not checked | Not verified | Not verified |
| Codex CLI | Not verified: no client session was run | Fixture-tested: pre-edit hook, one-time advisory note on live/stale holds (refusals for undeclared/unlinked/checkout rules) | Live-qualified (`codex exec` with `--dangerously-bypass-hook-trust`, CLI 0.163.0): local `codex-stop`. Fixture-tested: `remote-codex-stop`, `task-codex-stop` | Live-qualified (same mode): one block with feedback, then a pass after the fix. The 8-block bound was not live-tested; it is fixture-tested. Per vendor documentation checked 2026-10-20 Codex documents no cap of its own |
| Codex IDE/desktop | Not verified | Not verified: hook support is not checked | Not verified | Not verified |
| Grok Build (Cursor) | Not verified: no client session was run | Fixture-tested: pre-edit refusal (undeclared/unlinked/checkout rules) on `preToolUse`, one-time advisory notes just after the edit; not live-tested | Fixture-tested: `skill stop --agent cursor` handles lowercase `stop` (`conversation_id`, `workspace_roots`, `loop_count`) | Host limit / fixture-tested: Cursor's `stop` hook emits `{"followup_message": ...}` on block and `{}` on allow/cap rather than Claude/Codex `decision: block` / `stopReason` |
| Copilot | Not verified: no client session was run | Fixture-tested: pre-edit hook; VS Code gets one-time advisory notes on live/stale holds while Copilot CLI `preToolUse` has no non-blocking note field (both still refuse undeclared/unlinked/checkout rules); command hooks fail closed on crash or non-zero exit (not live-tested on Copilot CLI 1.0.120) | Not verified: no Stop adapter | Documented, not verified: Copilot CLI and cloud agent document `agentStop` with `decision: block` and `stop_hook_active`, capped at 8 consecutive blocks in the CLI. VS Code agent hooks (preview) document a `Stop` event; not verified. AgentSCM installs no adapter for either |
| Any MCP client | Fixture-tested: the hub's `POST /mcp` coordination tools ([hub](hub.md#agent-sessions-mcp-and-hook-endpoints)), the workspace [agent-task MCP](advanced/agent-workflow-tasks.md) and the local [reusable-workflow stdio server](advanced/reusable-workflows.md#local-mcp-front-door) are exercised with synthetic protocol clients, not live vendor sessions. Hub coordination tools are advice only. The local server's configure and check tools require explicit startup grants; its paths and backends are fixed by the operator. A model can still skip calls | Unsupported: MCP alone has no hook, so no edit is intercepted | Unsupported: MCP has no completion event | Unsupported |

Live qualification, 2026-10-20: one macOS machine, a synthetic fixture, a local native store, a Docker command check and a Claude review step. Claude Code print mode used `claude -p` with `--settings` pointing at a file written by `install-stop`. Codex used `codex exec` with hooks in an isolated `CODEX_HOME` `hooks.json` written by `install-stop`; hooks fired only with `--dangerously-bypass-hook-trust`, and a native workspace also needs `--skip-git-repo-check`. In both, an independent `skill-workflow check` confirmed a receipt for the current revision after the fix. Not live-tested: interactive Claude Code, Claude desktop/IDE, Codex interactive (`/hooks` trust), Codex IDE/desktop, the hosted `remote-*` stops and the agent-owned `task-stop` and `task-codex-stop`. The hosted and agent-owned stops are fixture-tested against a synthetic local HTTP hub harness, including token revocation, an unreachable endpoint, uncheckpointed edits and a stale subject.

Sources: the edit hooks and wiring are the "Implemented" fixture-tested row in the [roadmap](roadmap.md) and are described in [warn once](hub.md#warn-once) and [work intents](intents.md); the coordination and workspace MCP endpoints are described in [hub](hub.md#agent-sessions-mcp-and-hook-endpoints) and [agent-owned workflow tasks](advanced/agent-workflow-tasks.md); the Stop adapters are described in the [Stop hook guide](advanced/claude-code-workflows.md#opt-in-claude-code-stop-hook). Stop hooks are installed by `skill-workflow install-stop`, not by `init-repo`.

A Stop trigger only prompts the agent to run the check. Omitting, misconfiguring or bypassing a hook does not bypass native landing policy, which requires an exact-current receipt independently.

## Verified against

The file formats were checked against the vendors' public documentation in October 2026: [Claude Code hooks](https://code.claude.com/docs/en/hooks) and [MCP](https://code.claude.com/docs/en/mcp), the Codex documentation for hooks and MCP servers, [Cursor hooks](https://cursor.com/docs/hooks) and [MCP](https://cursor.com/docs/mcp), and the GitHub Copilot and VS Code documentation for hooks and `mcp.json`. In November 2026: [Factory Droid hooks](https://docs.factory.com/reference/hooks-reference), [its hooks guide](https://docs.factory.com/cli/configuration/hooks-guide), [MCP](https://docs.factory.com/cli/configuration/mcp) and [skills](https://docs.factory.com/cli/configuration/skills); Qwen Code's hooks and settings documentation and source ([QwenLM/qwen-code](https://github.com/QwenLM/qwen-code)); [Junie CLI hooks](https://junie.jetbrains.com/docs/junie-cli-hooks.html), [MCP](https://junie.jetbrains.com/docs/junie-cli-mcp-configuration.html) and [skills](https://junie.jetbrains.com/docs/agent-skills.html); Crush's hooks documentation and source ([charmbracelet/crush](https://github.com/charmbracelet/crush)). Matrix version 2 adds live CLI runs of Claude Code 2.1.304 and Codex CLI 0.163.0 (2026-10-20) and the vendor pages checked the same day: [Cursor agent hooks](https://cursor.com/docs/agent/hooks), [Copilot hooks configuration](https://docs.github.com/en/copilot/reference/hooks-configuration) and [VS Code agent hooks](https://code.visualstudio.com/docs/copilot/customization/hooks). In December 2026: the Grok Build terminal app's hooks, MCP servers and skills documentation and source ([xai-org/grok-build](https://github.com/xai-org/grok-build)). On 2026-12-10: [Grok Build (Cursor) hooks](https://docs.grok.com/build/agents-window/hooks) (cursor.com now redirects there; `~/.cursor/hooks.json`, `preCompact` and `postToolUseFailure` are still listed), [Codex hooks](https://learn.chatgpt.com/docs/hooks) (no `PostToolUseFailure` or `Notification`, which setup does not install), [Copilot hooks configuration](https://docs.github.com/en/copilot/reference/hooks-configuration), [Factory Droid hooks](https://docs.factory.com/reference/hooks-reference), [Qwen Code hooks](https://qwenlm.github.io/qwen-code-docs/en/users/features/hooks/), [Junie CLI hooks](https://junie.jetbrains.com/docs/junie-cli-hooks.html) and [Crush configuration](https://crush.charm.land/configuration/index). Antigravity's [hooks](https://antigravity.google/docs/hooks/), [MCP](https://antigravity.google/docs/mcp/), [skills](https://antigravity.google/docs/skills/) and [Gemini CLI migration](https://antigravity.google/docs/cli/gcli-migration/) pages. Vendors change these formats; if a generated file stops working, please open an issue.
