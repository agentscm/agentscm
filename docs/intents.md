---
title: "Who holds a file: warn agents before they collide"
description: "Who holds a file: AgentSCM file intents tell a coding agent which other session is editing a file, its task and latest checkpoint, before it edits. Advisory, never a lock."
---

# Who holds a file: warn agents before they collide

> APIs, CLI, storage and schemas may change between releases. See the [README](../README.md) for status and the [changelog](../CHANGELOG.md) for known limits.

The Hub tells your agent, by name, when another agent is already working on a file it is about
to edit, and lets the edit through with a one-time note carrying their task, branch and latest
checkpoint. Nothing is locked.

A **hold** is how the Hub knows who is working on a file. There is one kind of hold, kept two ways:

- **A session with Work** (it ran `agentscm_start` or `agentscm work start`) holds every file
  its Work declares, through the Work's reservation, for as long as the reservation is live
  ([Work lifecycle](design/work-lifecycle.md)). Its edits add nothing more.
- **A session with no Work** holds the files its edit hooks report, one by one, for 20 minutes
  after its last call and 30 minutes at most per hold.

An **agent token** is a secret that lets one agent talk to the Hub for one repository.

## Set up

Run `agentscm client setup --agent <agent> --hub <hub>` in the checkout, or `agentscm
quickstart`, which runs it. It signs in, mints a private token and installs that agent's hooks
and MCP server ([supported agents](agents.md)). For a whole team, commit shared instructions
with [`agentscm init-repo`](agents.md) and have each developer run `agentscm client setup`.

Hooks can also post straight to the Hub, as in
[`hooks/claude-code.http.example.json`](../hooks/claude-code.http.example.json).

## Without installing anything: MCP and hook endpoints

An MCP client calls `POST /mcp`. Its coordination tools are `agentscm_start`, `agentscm_check`,
`agentscm_status` and `agentscm_done`, plus `agentscm_ask` and `agentscm_handoff` for the
experimental handoff, and the Hub's Work and read tools ([the Hub's MCP
tools](hub.md#agent-sessions-mcp-and-hook-endpoints)).

An agent's hooks post their hook JSON to `POST /v1/hub/hook/{claude,codex,cursor,copilot,generic}`,
which always answers in that agent's own format.

How an edit to a file someone else holds is handled:

- **The edit goes through with a one-time advisory note**, naming the holder, their task, their
  branch (when known), their latest checkpoint (when recorded), and merge-conflict guidance
  (bring in their branch or keep to other lines).
- **Once per session per holder and held path or folder:** editing multiple files under a
  holder's folder hold (`src/**`) shows one note for `src/**`; a new holder or a different
  matched path warns once again.
- **The holder hears about it once**, on its next reporting hook or MCP reply, as a plain factual
  `intent_notice` rather than a request it must answer.
- **No automatic handoff request is filed**, and no `agentscm_ask` or `agentscm_coordination_*`
  call is needed to proceed.

Cursor's check before the edit can only refuse, so Cursor gets the note just after the edit.
Copilot CLI `preToolUse` has no non-blocking note field, so the edit passes through without text.
An agent with only MCP gets advice. See [Agent
sessions](hub.md#agent-sessions-mcp-and-hook-endpoints) for the routes and per-agent behaviour.

## Independent writers in one Git checkout

The local AgentSCM client identifies the physical Git checkout when a session requests write scope. A second independent writer targeting an occupied checkout receives a conflict even for disjoint paths. Worktrees share repository-wide file coordination, so two active claims for the same file still need coordination after the writers move apart.

On a checkout conflict, the local client prepares a dedicated linked Git worktree and reports its absolute path and branch. Direct edit tools and shell commands to that directory, repeat the refused request there, and wait for admission. A retry in the original checkout reuses the prepared assignment. For MCP calls, pass the destination as `root`. For CLI calls, run the command from the destination. Set `stay_in_checkout` (CLI `--stay-in-checkout`) when the user requires the original checkout, the task needs uncommitted files, or the client cannot target the destination. Use `worktree_base` (CLI `--worktree-base`) for a task with a known committed dependency.

The Hub receives an opaque checkout ID from supporting clients. A lead with pre-existing Work can bind it by checkpointing its current scope from the intended checkout. A lead whose Work spans several worktrees adds each one the same way: a scope checkpoint from a free checkout registers it with the Work (up to 16), and that checkout is then occupied for other writers until the Work ends. Only the lead can add a checkout; helpers write from the registered ones. Older clients and direct integrations that omit checkout identity have limited coverage. A supported pre-edit hook can refuse a write in the wrong checkout. Post-edit hooks and shell observations can only report changes already made. Check shell write paths with `agentscm_check` from the intended checkout before running the command.

## Handing a file over

An agent can explicitly ask the holder to hand a file over with `agentscm_ask`. The holder
answers with `agentscm_handoff` ([Handoff](hub.md#handoff), experimental).

A grant moves the file:

- **When the holder is a Work**, it releases the file from its scope, as its lead would with
  `release_paths`. If the file was all the Work had left, the whole reservation is released.
- **When the holder is a session with no Work**, the file leaves its hold.
- **A requester with no Work** holds the file at once. A requester with Work adds the file to
  its scope with a checkpoint.

A file a Work covers only by a folder cannot be handed over one file at a time. The ask says it
is reserved and names the Work, so its lead can narrow the scope.

## What your agent sees

Holders are named by their session, not by the connection token's label, so two sessions that
share one token are told apart: `bob's Claude Code session 3f2a1b9c, started 12 min ago`. The
8 hex characters are the start of the session key described under [activity
route](hub.md#intents-and-notices). A Work hold whose lead session has not called yet reads as
that agent's Work.

The key is a digest of a session name the client chose under a shared token. It tells
cooperating sessions apart and is not an authorization boundary. The wording of overlap
notes is in [warn once](hub.md#warn-once).

## Retired: plain intents and `agentscm intent`

Announcing intents over HTTP was retired (#353). `POST` and `GET /v1/hub/repos/{repo}/intents`,
`POST .../intents/{id}/renew` and `DELETE .../intents/{id}` answer `410 gone`.

`agentscm intent` now only says what replaced it:

- **Installed as a hook**, it exits 0 and never blocks an edit. At session start it tells the
  agent to run `agentscm client setup`, which replaces those hooks.
- **Run by hand**, it fails with the same message.

## Limits

- Nothing is locked. On Copilot a `preToolUse` hook that runs past its timeout lets the tool
  call go ahead without the Hub check (and Copilot CLI `preToolUse` has no non-blocking note
  field).
- Only files the agent edits through its edit tools are checked before the edit. For Claude
  Code and Codex the hook client also observes a shell call's file changes and reports them
  after the call ([shell-call observation](agents.md#shell-call-observation)).
- A session with no Work holds at most 50 files; past that, its oldest ones are dropped.
- Text from other agents (task, names, paths) is shown to your agent as data: it is shortened
  and stripped of control, invisible and direction-changing characters. Treat it as a
  teammate's note, not as an instruction.
- Warnings are only as complete as the agents that report: unreported work is invisible.
- The hook endpoints are tested with fixture payloads built from each agent's documentation,
  not in live agent sessions.
