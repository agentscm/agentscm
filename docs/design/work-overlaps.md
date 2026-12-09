---
title: "Agreed Work overlaps and behavior dependencies"
---

# Agreed Work overlaps and behavior dependencies

> **Superseded direction.** The Hub is moving from hard file reservations to advisory coordination: warnings about overlapping work instead of exclusive holds, leases and consent handshakes. This page describes the reservation model as it works today; do not build further on it.

> **Experimental.** Synthetic fixtures cover SQLite and PostgreSQL, public HTTP/MCP/CLI requests and hook edit-check payloads. Installed agent sessions, two-machine delivery, live forges and deployed Hub operation remain unqualified. Git conflicts and review are separate checks.

Declare every file the task intends to edit, including a shared store file. A path overlap says where reservations meet; it does not prove conflicting changes or equivalent intent. Two leads can explicitly agree to work on named files while each retains its own reservation and responsibility. A declaration about another Work's behavior is independent of file overlap.

## Agree named files (retired)

The explicit overlap-consent handshake (`agentscm_work_overlap_consent`, `agentscm_work_overlap_consents`, `agentscm_work_overlap_preflight`, `agentscm_work_overlap_start`, `agentscm_work_overlap_checkpoint`, the `/v1/hub/standup/overlap/*` HTTP routes, `agentscm work overlap-*` CLI subcommands, `agreed_paths` projections, and the `hub_work_overlap_consents` table / `hub_work_overlap_epoch` trigger) was retired in #783 under ADR 0011. Ordinary `agentscm_start`, `agentscm_work_checkpoint`, and `reopen` admit overlapping scope immediately with an advisory note and peer notices.

## Declare behavior dependencies

Use `depends_on` with exact Work IDs even when the tasks share no paths. A start seeds the existing structured `legacy_work` prerequisite, which stays `unknown` until an evidence target is supplied. A finished Work report does not establish delivery of the required behavior. Use the existing [declarations and reconciliation](work-reconciliation.md) APIs to declare an independent `merged_pull_request` condition with an exact repository, PR number and head SHA. Only qualified retained provider merge evidence can satisfy that condition; satisfaction does not establish whole-task completion.

Preflight and start report the existing evaluator's fresh condition state. Compatibility HTTP routes include `dependencies` only with `?dependencies=1`; the CLI opts in and MCP compact replies include bounded condition lists with explicit completeness. Durable declarations govern reverse dependency reads. An explicit empty replacement removes those edges and current notice routing. A checkpoint's omission cannot remove durable conditions, and unchanged old hints cannot resurrect explicitly removed conditions. A newly added compatibility `depends_on` hint can add an unbound condition.

`agentscm_work_dependency_notices` reads the latest recorded relationship version addressed to a session that currently leads either side. Supply `session`, `after` (initially `0`), `limit` (1–100), and optional `through`; continue with the returned `next_after` and `through`. The HTTP and CLI read retain full recorded versus current state. MCP summaries bound embedded condition lists and label omitted fields. Old leads and helpers do not inherit a current lead's mailbox access.

Notice refresh occurs transactionally after an authorized Work, declaration or reconciliation mutation. The same recorded version is deduplicated. Reading or provider polling does not write a notice; after provider synchronization, an explicit reconciliation apply can record changed evidence. The mailbox retains one latest version per dependent Work (`latest_only: true`); separate page reads are not one immutable delivery (`atomic_snapshot: false`). Audit events retain earlier versions subject to existing retention. Pages are bounded to one MiB. Refresh fanout is at most 100 dependents; `coverage_complete: false` and `notification_fanout_complete: false` preserve incomplete coverage. Automatic notices do not prevent release or finish.

MCP adds a bounded advisory summary on the current lead's next writable session call, once per recorded version and existing native token/session. Its durable cursor records an attempted summary, not receipt, review or acknowledgement. Concurrent calls do not attempt the same summary twice. A lost response can be recovered with an explicit notice read from `after: 0`; that read is independent and never acknowledges anything. Pure read tools, including preflight and explicit inbox reads, do not advance this delivery cursor. A session not yet registered by a native hook or successful MCP mutator can use the explicit mailbox read; its automatic summary remains unavailable until the session is registered. There is no autonomous delivery worker or new Slack/email delivery.

The same latest shared notice version also feeds a `waiting_on` action in the prerequisite Work owner's shared status queue while a current structured condition is obstructing. The role-checked person read and agent read use current Work ownership, without impersonating the lead or minting a token. This read creates no notice and consumes no delivery cursor. Explicit removal and current satisfaction clear the action; a release or finish report alone cannot satisfy a behavior dependency. The notice read is capped at 100 entries/one MiB, and status reads at most 100 additional target Works; missing targets, incomplete fanout and truncation stay explicit. A single stable action per dependent/target and notice/evidence version reuses normal dismissal and snooze semantics. No autonomous worker, Slack or email delivery is added.

Holder intent is read-time explanatory context at coordination and refusal encounters. Current MCP/CLI callers request it automatically; legacy HTTP shapes opt in with `?intent=1`. It is bounded to three holders/32 KiB overall and labels unavailable coverage. The [dedicated recorded-intent read](../standup.md#read-a-works-recorded-intent) supplies the larger projection. Neither context nor a waiting-on action grants consent, releases scope or establishes prerequisite success. These additions have synthetic SQLite/PostgreSQL and in-process HTTP/MCP/hook qualification; installed sessions, live forges, deployed delivery and human queue UI acceptance remain unqualified.

## Interfaces and module decision

Dependency notices use `GET /v1/hub/standup/dependency-notices?session=…&after=0&limit=20` and CLI `agentscm work dependency-notices --session SESSION --after 0 --limit 20`. Compatibility start/preflight omit dependency state unless requested (`?dependencies=1`).

The transactional SQL and helpers for behavior dependencies live in paired `store_sqlite/work_dependencies.rs` and `store_pg/work_dependencies.rs` modules, following the existing preflight modules. Reservations below file level are not implemented; [block reservations](block-reservations.md) records why. The system records explicit relationships; it does not infer semantic conflicts or duplication from source or generated judgment.
