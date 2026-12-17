---
title: "Design: Work outcomes and scope reservations"
---

# Design: Work outcomes and scope reservations

> **Status: design for issue #310; the rules, store operations, routes and MCP tool are in the
> tree.** Nothing here is a released capability until the change has merged. Advisory holds and
> participant bounds are section 8 (liveness leases and agent recovery were later retired), and the
> web-session recovery inspection, previews and batches are section 9. Not part of this design:
> status relabeling (#315) and claim repair (#316).

Today `WorkState::Finished` is both the end of the Work and the release of its scope. Two things
are mixed: why the Work ended, and whether it still blocks other agents. This design separates them.

## 1. Outcome is metadata, not a state

`WorkState` keeps its five values: `active`, `blocked`, `paused`, `finished`, `handover`. A new
nullable column `hub_work_items.terminal_outcome` holds `completed`, `abandoned` or `superseded`
and is set only when the state is `finished`. A `finished` row with a NULL outcome means it was
reported finished before this version and the outcome was never stated. The migration does not fill
it in. A `finish` checkpoint written by this version sets `completed`, attributed to an agent
report.

Reason: `WorkItem`, `WorkStartResult`, `WorkOverview` and `WorkStartConflict` use
`deny_unknown_fields` and older CLIs decode them into typed values. A new `WorkState` value would
fail to decode in those clients. A new optional column read only by new code does not.

Cost: an older client shows abandoned and superseded Work as `finished`, and cannot tell them from
completed Work. Review remains the `handover` state; no review sub-kind is added here.

## 2. Reservation is separate from declared scope

`scope` stays the declared intended scope. A new nullable column `hub_work_items.reservation_basis`
says whether the Work holds a reservation on that scope and how it got it:

- `legacy_implicit` (wire name `implicit`): the migration sets it for every row whose state is not
  `finished`, so no decision is invented. A pause or handover checkpoint converts `admitted` to it;
  a takeover sets `admitted`.
- `admitted`: acquired by fresh admission: a new start, takeover or resume of released Work, or reopen.
- NULL: no reservation. Unfinished Work may have NULL. Finished Work always has NULL.

A held reservation covers the current declared `scope`. Every overlap check, in both stores, reads
`reservation_basis IS NOT NULL` instead of `state <> 'finished'`: scope overlap, preflight overlap and
rename-alias scan, overview overlaps and request resolution. Work with no reservation changes its
own scope without an overlap check. The bound on overlap results (101 rows, `WorkOverlapIncomplete`)
counts reservations. Takeover or resume of Work with no reservation needs fresh admission: the
overlap check runs, the basis becomes `admitted`, any overlapping live Work is returned in
`overlaps` (with an advisory note in MCP and `?overlaps=1` over HTTP) and each overlapping peer is
notified. With a matching `takeover_generation` any token of the owner may resume such
Work in any state, even when the claim is not stale, so a released `blocked` item can be resumed
and a rotated token works; other owners keep the ordinary takeover rules. Progress, decision and
blocker checkpoints on unfinished Work with no reservation are refused with `HubError::Invalid`
saying to resume first. Pause, handover and finish checkpoints stay allowed, and an exact replay
resolves before this check.

## 3. Transitions and authorization

A new store operation `work_transition` runs in one transaction. It is idempotent by `operation_id`
and fenced by both `expected_updated_seq` and `generation`. An exact retry returns the stored
receipt and the current item and acquires nothing. The sequence fence also passes when `expected_updated_seq` is a recorded event of the Work and every later event of it is `work_joined`, so a participant joining or changing role cannot expire an owner's cleanup. This does not apply to `prune_participants`, which requires the exact `expected_updated_seq`: a participant that rejoined after the plan was read must not be removed. A different request with the same `operation_id`
is refused. A bounded, sanitized reason is required.

Actors:

- `lead`: an agent token whose session equals the lead session, not read-only.
- `owner`: a web person whose user id equals the item owner, or an agent token of that owner, not
  read-only, with a named session.
- `admin`: a web person with the administrator role.

Anything else, and any read-only token, is unauthorized. A revoked or expired lead token does not
block the owner or an administrator. The actor is recorded as itself and never written as the lead.

The same owner and the same session keep the lead when the presented token or agent label changes.
That carry updates `lead_token` and `lead_agent` in one transaction, appends `work_lead_credential`,
and leaves the generation where it is. The event names the session and the previous and new agent
labels. It carries no token id. A different owner is refused with `LEAD_SESSION_MISMATCH` and
learns nothing about the lead. The same owner on a different session gets that code, the recorded
lead agent and session, and the takeover call: `agentscm_start` with `work_id` and the current
`takeover_generation`. HTTP and MCP pass the code, and any message that starts with it, through
the way they pass `SESSION_REQUIRED`. Carry runs on checkpoint and on a session touch that
identified the session, either by naming it or by arriving through a hook. An omitted MCP session
does not carry, including when session resolution would land on the lead session. Before the touch
heals the credential, startup context and `agentscm_status` say so, for the same owner only. The
touch bumps `updated_seq`, so the next checkpoint sends that newer seq. A checkpoint compares
`expected_updated_seq` before it carries, and a refused checkpoint writes nothing. Generation
fencing and session resolution stay as they are.

| Transition | Allowed from | Lead | Owner | Admin | Effect |
|---|---|---|---|---|---|
| release | unfinished, reservation held | yes | yes | yes | reservation cleared, generation +1, `active` becomes `paused`, other states kept |
| complete | unfinished | yes | yes | no | `finished`, outcome `completed`, reservation cleared |
| abandon | unfinished | yes | yes | yes | `finished`, outcome `abandoned`, reservation cleared |
| supersede | unfinished | yes | yes | yes | `finished`, outcome `superseded`, reservation cleared; names another Work in the same repository |
| reopen | finished | yes, agent only | yes, agent only | no | fresh admission, described below |
| prune_participants | any state | no | yes | yes | removes the listed non-lead participants (`participants`: `token` and `session`, 1 to 100, no repeats); state, generation, lead, outcome and reservation are unchanged; needs no reservation |
| release_paths | unfinished, reservation held | yes | yes | no | releases the named paths and keeps the rest (`paths`, each an exact scope entry); state, generation and lead are unchanged |

Every other combination is refused with `HubError::Invalid` or, for an unauthorized actor,
`Unauthorized`. `complete`, `abandon` and `supersede` bump the generation unless the actor is the
lead session, so an older session is fenced. `release` never changes `current`, the blocker or the
outcome. A blocker stays in the snapshot through release and terminal transitions as history. A
terminal transition by anyone does not write a checkpoint in the agent's name; the event records
the actor and reason.

`prune_participants` repairs a full participant list, which refuses a resume or reopen from a new
session at 100 participants, and Work joined before the cap on participants from other owners,
which can hold more than 25 of them. Every listed pair must be a current non-lead participant, or
nothing is removed. The rows are deleted in the transaction of the transition, the live intent of
each removed session is released unless that session is eligible on other Work, and the
`work_transition` event names each removed participant by owner, agent and session, never by
token. It is excluded from the operational projection's `remedies`, while recovery offers it as the `prune_participants` remedy and proposes it from the `participant_cap` finding. Its event is not a lifecycle or outcome change: outcome provenance and recent outcomes skip it.

`release_paths` frees named paths while the Work keeps the rest, so overlap notes to other sessions stop naming them
without the whole Work being released. It is for the lead or the owner (an agent with a named
session, or the owner as a person); an administrator and the repository policy may not request it.
`paths` is required, deduplicated and sorted, and every entry must be an exact entry of the
Work's current scope: a path only covered by a directory entry, or not in scope, refuses the whole
request and the refusal names it. At least one entry must remain; to release everything use
`release`. The scope shrinks in the transaction of the transition, with no generation, state,
lead change, and it requires the exact `expected_updated_seq` like
`prune_participants`. Only the released paths leave the intents of the participant sessions and
of the participants' tokens' session-less intents. Each open coordination request that targets the
Work and asks for a released path gets the existing `coordination_target_released` event with a
`paths` field; the status is unchanged. A checkpoint that narrows the scope records the same event with the paths it dropped, so a requester sees them as released too. The `work_transition` event records `released_paths`.
A start is admitted whatever it overlaps ([section 8](#8-advisory-holds-and-participant-bounds));
`work_scope_overlaps` over live reservations decides only which holders its advisory note names,
so a released path is no longer named, and no queue holds it. A release only
shrinks the caller's own scope, so it never moves a file another live Work holds. Like `prune_participants` it is excluded from the
operational projection's `remedies`, and its event is not a lifecycle or outcome change.

Reopen requires a session, generation, `expected_updated_seq`, `operation_id` and reason, and always
runs the overlap check whether or not the client ran preflight. Scope overlap is advisory: reopen
succeeds, returns any overlapping live Work in `overlaps` (with an advisory note in MCP and
`?overlaps=1` over HTTP), and notifies each overlapping peer. On success the state is `active`, the outcome is NULL (the old outcome stays in
event history), the basis is `admitted`, the generation is +1 and the caller is the lead. The
previous lead session is fenced and its released intent stays released. A person cannot reopen,
because a lead needs an agent session.

A checkpoint on finished Work is refused; an exact retry still returns its receipt. A start with
`takeover_generation` on finished Work is refused with `HubError::Invalid` naming reopen, even when
the claim is stale. A helper or reviewer joining finished Work is still allowed and acquires nothing.
Ordinary takeover permissions are unchanged; tightening stale takeover belongs to #311.

The pure decision function and the sorted remedies are implemented in `work_lifecycle.rs` and
verified exhaustively in `work_lifecycle_test.rs` across all 567 valid
`(lifecycle × transition × actor × via)` combinations — four unfinished states × held/unheld plus
finished, which never holds a reservation — (with a golden snapshot at
`engine/tests/fixtures/work_lifecycle_matrix.snap`). The table and state diagram below are
generated from `decide_transition` and `work_transition::apply` and checked against this file by
unit tests (starts and checkpoints are outside `work_transition`):

<!-- BEGIN GENERATED: work-transition-matrix -->
| Transition | Allowed from | Lead (agent) | Owner (agent) | Owner (person) | Owner (policy) | Admin (person) | Next state | Reservation |
|---|---|---|---|---|---|---|---|---|
| `release` | `active`, `blocked`, `paused`, `handover` (held) | yes | yes | yes | yes | yes | `active` -> `paused`; others kept | cleared |
| `complete` | `active`, `blocked`, `paused`, `handover` | yes | yes | yes | yes | no | `finished` | cleared |
| `abandon` | `active`, `blocked`, `paused`, `handover` | yes | yes | yes | yes | yes | `finished` | cleared |
| `supersede` | `active`, `blocked`, `paused`, `handover` | yes | yes | yes | no | yes | `finished` | cleared |
| `reopen` | `finished` | yes | yes | no | no | no | `active` | held |
| `prune_participants` | any state | no | yes | yes | no | yes | unchanged | unchanged |
| `release_paths` | `active`, `blocked`, `paused`, `handover` (held) | yes | yes | yes | no | no | unchanged | held |
<!-- END GENERATED: work-transition-matrix -->

<!-- BEGIN GENERATED: work-transition-diagram -->
```mermaid
stateDiagram-v2
    active --> active : prune_participants / release_paths (held, keeps hold)
    active --> paused : release (held, clears hold)
    active --> finished : complete, abandon, supersede (clears hold)
    blocked --> blocked : release (held, clears hold) / prune_participants / release_paths (held, keeps hold)
    blocked --> finished : complete, abandon, supersede (clears hold)
    paused --> paused : release (held, clears hold) / prune_participants / release_paths (held, keeps hold)
    paused --> finished : complete, abandon, supersede (clears hold)
    handover --> handover : release (held, clears hold) / prune_participants / release_paths (held, keeps hold)
    handover --> finished : complete, abandon, supersede (clears hold)
    finished --> active : reopen (acquires hold)
    finished --> finished : prune_participants
```
<!-- END GENERATED: work-transition-diagram -->

## 4. Release semantics

Release drops the reservation and keeps the Work, its history and its claim data. Terminal transitions end the Work and drop the reservation.
Finished Work holds nothing under any outcome. A merged pull request changes outcome or reservation
only through the two Hub steps below: an opted-in release, and the completion of merged Work.

Shared status names the lead agent of unfinished Work whose merge was observed, and says that only its close is left: the lead completes it, or resumes it if more remains. A routine handover also names the lead agent and sets `needs_you: false`, whether or not a merge is observed. A handover carrying an unresolved `item.blocker` still asks the person and shows the specific reported blocker. Routing uses structured state and blocker fields, without interpreting `next_action` prose. The Hub does not complete Work or release its reservation from a handover. From a merge it does two things. It completes unfinished Work (blocked and handed-over too) whose every pull request merged, whose source issue (when it has one) that pull request closed as completed, even while its lead session is live (completion on an issue's close or after long quiet still waits for no live session); see [Completion of merged Work](../standup.md#completion-of-merged-work). And a repository can opt in to releasing a hold whose Work's merged pull request closed its source issue as completed. Both are transitions by the policy actor (`via` `policy`, the owner's standing, no login, release or complete only; the sync poll may also abandon Work quiet for a week, once). The release is at most once per Work, and only when every pull request of the Work merged, with the reason "Released by repository policy" and an operation id beginning `repository-policy:`; see [Automatic release of a merged Work's hold](../standup.md#automatic-release-of-a-merged-works-hold). The completion's outcome reads `hub_observed_merge`, so it is never mistaken for the agent's own report. The same poll completes Work whose source issue was closed as completed after it began, by anyone, when its pull requests all merged or it has none; that outcome reads `hub_observed_issue_close`. A Work with several branches (the checkpoint's `branches`, primary first) counts as merged only when a pull request from every listed branch merged after the Work was created. Dropping a branch from the list removes it from that rule. A source issue must be closed by the primary branch's pull request. The list lives in the Work's stored snapshot with no migration, so a Hub from before this change cannot read a Work that has several branches.

## 5. Atomic side effects

In the same transaction, in both stores:

- An audit event `work_transition` records the transition, the actor (kind, id, login, how it
  authenticated), the reason, the prior state, basis and outcome, the generation and the
  `operation_id`. For an owner or administrator it also records the lead it acted on. A Work version
  is saved the way a checkpoint saves one.
- Release and terminal transitions, and a `finish` checkpoint, run one shared cleanup. It releases
  the live intent of every participant session and the lead through `release_session_intent`, and
  the session-less intents (announced through the plain route, tied to no session) of the tokens of
  those participants whose paths overlap the Work's scope. This must work when tokens are revoked.
- Open coordination requests that target the Work, or name it as their proposed Work, get a new
  event kind `coordination_target_released` and a saved version with their status unchanged, so a
  responded request stays responded. No request is resolved automatically. All of them are
  processed; creation already bounds how many exist. A reopen that changes the lead session
  retargets the requests that target the Work, as a takeover does, so they wait for the new lead. A resume or takeover retargets them only when the lead token or session changes; the same lead resuming leaves their status alone.
- Release and terminal transitions are cleanup and succeed at the payload quota; the accounting
  records the change without refusing. A `finish` checkpoint keeps the normal capacity check for
  itself and records its cleanup rows without one, so the cleanup never causes a refusal. Reopen
  (including its retarget) uses the normal capacity check.
- The new event kinds are added to the `hub_events_no_delete` trigger in the new migration (recreated
  with the full list), the compaction and history lists in both stores, and the UI event list.

The legacy fallback is closed in the same change. The managed-touch guard (named-session routes: touch,
check, hooks and MCP) refuses sessions linked to Work that is finished, fenced by generation or has no
reservation.

Since #353 a session holds its files one way at a time. While it is eligible on Work, the Work's
reservation is its hold: it writes no intent, and the files it has touched are kept on its session row
only so each is checked against other holders and pull requests once. A session with no Work holds the
files its hooks report in a session intent. Other sessions read both kinds as holds: an edit
overlapping either a Work hold (exact file or folder) or a session intent passes through with a
one-time advisory note carrying the holder's intent, branch and latest checkpoint, and is never
refused. A handoff granted by a Work's lead releases the file through `release_paths`, or the whole
reservation when the file was all it held. Releasing or ending Work therefore frees its files with its
reservation; there is no intent to release. The plain intent routes were retired and answer `410 gone`.

Resuming released Work (no reservation) needs a start with the current `takeover_generation`. Any
token of the owner may do it in any state, and the claim need not be stale; the admission check then
runs. While no reservation is held, progress, decision and blocker checkpoints are refused with a
request to resume first, so a re-reading lead cannot flip the state to active with nothing held.

One case needs no generation: the lead token and session that name paused Work by `work_id`, when
the latest thing that cleared its hold was that session's own end (the auto-pause, or plain
`agentscm_done`), are admitted again through the same check, and the start acquires the claim. A
release by a person, policy, remedy or transition, or a takeover or reopen after that end, leaves the
takeover rules above.

A claim is current while the lead's token is valid and any of these holds: a check-in within
`CLAIM_STALE_SECONDS`, a call from the lead's session within `SESSION_TTL_SECONDS` (hook and MCP
traffic), or a reported wait for its person. Start admission and the operational `freshness` read
this, with no extra write per call; operational reads do not see waits, which live in the Hub
process.

`agentscm_done` and every session end release any session intent in one transaction, on both
stores. Explicit `agentscm_done` also pauses the active Work the session leads and releases its
reservation in that transaction: a session that stopped holds nothing, open asks to it lapse,
coordination requests aimed at it read released, and later starts' advisory notes no longer name it.
The paused Work keeps its record, scope and resume path (a resume is a start). If the pause fails,
nothing is written: the intent stays held and the end can be repeated. Blocked Work stays blocked,
and paused, handed-over and finished Work are not found, so a repeat of an end that committed
changes nothing. A session with no Work still releases its intent.

No automatic session end releases or changes the Work the session leads: neither a hook's session
end nor the protocol-1 lifecycle end (the `SessionEnd` hook's explicit end and an observed process
exit). Some clients end the session after every turn and start it again under the same session id,
so the end may be only the gap between two turns. The Hub releases any session intent and ends the
session, writing no Work event: such a client costs no Work event per turn, and nothing automatic
reaches other agents' catch-up. Active, blocked and paused Work keep their reservations. A session
that returns leads its Work as a session that never ended does; a protocol-1 client registers a new
incarnation first. Only `agentscm_done` and person, policy or remedy transitions release. The end also removes the session
from the live sessions shared status reads (section 10), so between two turns the Work reads quiet
once its lead's last report is older than `CLAIM_STALE_SECONDS`, until the session calls again. A
session that returns later for another task is told to end that Work first, as any session that
leads active Work is. `agentscm_done` always pauses and releases, because it is the agent's own
word.

`agentscm_done` with `outcome: complete` first applies the `complete` transition to the unfinished
Work the session leads (active, blocked or paused), fenced by the generation and sequence the Hub
reads just before, with operation id `mcp-done-complete-<work>-<generation>` so a retry replays.
The `summary` becomes the reason as one line of at most 500 bytes. The release then finds no Work
to pause. If the completion fails, the release still runs and pauses the Work, and the call returns
the completion's error, so the files are never left held; a retry completes the paused Work. Without
`work_id`, a paused Work is not completed when this session has led a newer Work since it paused
and that Work is finished (the Hub completes merged Work): the call completes nothing and names the
paused Work's id, which `work_id` then completes. After
a completion, the session's next edit needs a new `agentscm_start`, and the reply says so.

## 6. The WorkOperationalV1 projection

`WorkOperationalV1` has `schema_version: 2` and `deny_unknown_fields`. Fields: `work_id`, `state`, `generation`, `updated_seq`; `outcome` (`value` of `completed`, `abandoned`, `superseded`, `unstated` or `none`, with a `provenance` of `agent_report`, `person`, `admin`, `hub_observed_merge` (the Hub completed it after observing its pull request merge), `hub_observed_issue_close` (the Hub completed it after observing its issue close as completed), `hub_lapsed` (the Hub abandoned it after 7 quiet days) or `unknown`); `reservation` (`status`, `basis`, `scope`, `holder_agent`, `holder_session`; never a token id); `report` (time and kind of the last agent report); `freshness` (the existing claim status); `activity` (`unknown`, because work-reservation leases were retired); `merge` (`hidden_by_merged_pr` and a status: `observed` when the legacy merged-branch predicate below matches, `none` only when the Hub knows its forge pull-request read reached back to the Work's creation and the merge rule applies to the Work, otherwise `unknown`); `actionable` (a recipient of `lead`, `owner`, `admin` or `none`, with a reason); `remedies`; and `completeness` (`complete` and the list of `unknown` field names).

`reservation.status` is `held` while the Work holds a reservation and `none` when nothing is held. `actionable` is derived from stored facts and that status (state, reservation, merge observation), so the only field that follows the request clock is `freshness`. Finished Work and Work with no reservation name no recipient. A held reservation with a legacy merged-branch observation, or held by paused or handed-over Work, names the owner. A held reservation on active or blocked Work names the lead. The reason says which in plain words. `completeness.unknown` also lists `freshness` when the claim status is unknown and `outcome_provenance` when a stated outcome has no surviving event that says who stated it.

Remedies are the transitions the matrix allows from the state and reservation, sorted by name and
marked `requires_authorization`. They are not filtered by caller. Activity is always listed as
unknown, so `complete` is false for every item. Ordering is by work id and no
request-time value enters any digest; no digest is added here.

Recent outcomes list a Work item as a completion only when its last version is a `finish`
checkpoint, newest first. Abandoned, superseded, released and reopened Work do not
appear, and neither does Work ended by a `complete` transition: a transition leaves the Work's
current summary unchanged and records no author for one, so listing it would show a stale summary
under the lead's name. A `complete` transition is visible through the Work's history and the
operational projection (outcome and provenance). The Hub records no completion observation for a
`complete` transition; completion observations stay checkpoint-only.

Delivery without breaking strict older decoders: `GET /v1/hub/standup/work/{id}/operational`;
`GET /v1/hub/standup/operational` for every reservation-holding Work in the repository including
merged Work that still holds scope, ordered by id, at most 100, with a `complete` flag. `WorkOverview`
itself is unchanged; the HTTP and MCP surfaces add an `operational` key to its JSON (the projection of every
reservation-holding Work). `WorkStartConflict` and `WorkPreflightResult` gain an `operational` list of the
overlapping Work, skipped when empty. Over HTTP all of these are filled only when the request carries
`operational=1`; MCP always fills them, so they appear whenever there is something to report. Only
a conflict result carries `operational`: the HTTP error bodies for `WorkPreflight` and
`WorkCoordinationRequired` do not. The `operational` key of an overview is fitted to what the overview
leaves of `MAX_BRIEFING_BYTES`: entries that do not fit are shed and `complete` turns false. The
`operational` flag on `start` and `preflight` ignores other unknown query parameters, as those routes
always did; the overview query stays strict. The agent route is
`POST /v1/hub/standup/work-transition`, the person route is
`POST /v1/hub/session/work/transition` with a web sign-in and CSRF check, and the MCP tool is
`agentscm_work_transition`. The web-session recovery read, previews and Hub task page actions of
section 9 build on these routes.

## 7. Migration and mixed-client behavior

- Old records keep a NULL outcome. Finished Work reported before the migration reads as `unstated`.
- Every unfinished row is backfilled `legacy_implicit`, so what was held before stays held after.
- Migration `work_reservation_leases_retire` retires work-reservation leases: it rewrites any
  historical `'retained'` basis to `'admitted'`, drops `hub_lease_clock`, drops
  `reservation_renewed_at`, `reservation_expires_at` and `reservation_grace_at` from
  `hub_work_items`, and drops `tool_activity_at`, `open_calls` and `open_call_at` from
  `hub_sessions`.
- Older clients decode all existing responses unchanged and read `abandoned` and `superseded` Work
  as `finished`. They do not see the optional `operational` fields unless they ask for them.
- The schema change is a named migration. After it has applied, an older server binary is refused,
  so rolling the server back requires restoring a backup taken before the migration.
- Older CLIs that send a start or checkpoint keep working. Taking over finished Work is now refused
  for every client, and the error names reopen.

## Reconciliation visibility

Issue #312 keeps every held reservation visible in overview and briefing pages. The legacy `hidden_by_merged_pr` operational field retains the old heuristic observation for strict compatibility; it does not mean a held reservation is now hidden. Its predicate requires a provider-confirmed merge on the same non-base branch, no reported blocker, and a provider `merged_at` at or after the Work's last check-in, with the existing automatic-pause exception. A subsequent handover can therefore leave an older merge visible in durable catch-up while operational `merge.status` is `unknown`. Routine handover routing does not relax that predicate or let an older merge describe resumed work. Durable reconciliation uses explicit stable-repository PR/head conditions, retains owner-controlled reservation disposition and existing authorized remedies, and never changes outcome or reservation from a merge alone. See [Work reconciliation](work-reconciliation.md).

## 8. Advisory holds and participant bounds

Work reservations no longer carry liveness leases, automatic expiry or reclaim. Overlapping
starts, scope checkpoints, reopens and file edits are admitted immediately with one-time advisory
notes carrying the holder's intent, branch and latest checkpoint; no edit or start is refused
because of a hold, and `LEASE_LAPSED` and `retain` are retired.

- A reservation stays until its lead completes, abandons, supersedes, releases or narrows it, or
  the Hub completes merged Work or abandons Work quiet for 7 days.
- Taking over Work that holds a reservation follows the claim-age rule (`CLAIM_STALE_SECONDS`),
  plus `handover` Work and the owner's own unreserved or paused Work.
- Any writer on the repository may join Work as a helper or reviewer, but a Work item takes at most
  25 participants from other owners (`MAX_OTHER_OWNER_PARTICIPANTS`). That bounds what other
  owners add to cleanup and `updated_seq`, and keeps the rest of the 100 participants for the
  owner's sessions, so other owners cannot block a resume or reopen.

## 9. Recovery: inspect, preview, apply (web session)

`work_recovery.rs` turns the projection and the transition rules into answers for web sessions and
for MCP start refusals: what is active, what needs the owner, what can resume, why each item still
exists, what ending it would reach, and which remedies are permitted. It adds no authority. The
store operations of section 3 stay the only writers. The agent recovery MCP tools
(`agentscm_work_recovery`, `agentscm_work_recovery_preview`), agent HTTP routes
(`POST /v1/hub/standup/recovery{,/preview}`) and CLI recovery subcommands (`work recovery`,
`work recovery-preview`, `work repair`) were retired; agents inspect Work with
`agentscm_work_status` and act with `agentscm_work_transition`. The web-session routes
(`POST /v1/hub/session/work/recovery{,/preview}`) remain for web sessions; the self-hosted Hub
serves no web UI, and AgentSCM Hosted's web UI uses them.

### Inspection

One store read, `work_recovery_read`, runs in one transaction on both stores and never writes. It
reads the page of the reader owner's unfinished Work by id after a cursor (at most 50), or one
`work_id` of the repository whoever owns it; with up to 32 paths it also reads the live holds over
them (the admission overlap scan, so the exact path pairs and the 100-holder bound are the
admission's) and the owner's unfinished Work whose declared scope overlaps them (at most 100
scanned, 25 listed). For every listed Work it reads the open coordination requests that target or
propose it and the unfinished Work whose `depends_on` names it, 25 each plus one to say the list
was cut. The named migration `work_recovery` adds an index on `hub_work_relations(related)` for
that read.

Each item carries the caller's standing (`lead`: its token and named session lead it; `owner`: the
owner, or another session of an agent of the owner; `admin`: a Hub administrator signed in on the
web; `other`), a bucket (`active`, `needs_you`, `resumable`, `finished`, `other`), a sentence on why
it still exists, the follow-up that a release or an end keeps (next action and blocker), the
affected requests and dependents, the projection, and every remedy.

### Remedies

A remedy is a transition (`release`, `complete`, `abandon`, `supersede`, `reopen`), `resume` (a
start with `takeover_generation`, a fresh admission) or `handover` (the lead's handover checkpoint,
optionally with a narrower scope). Each is permitted or refused for this caller with a stable code,
decided in this order: a read-only token; for a transition, the standing and the matrix of section
3; for a resume or handover, a person or an unnamed agent (`needs_session`) and finished Work
(`wrong_state`, reopen instead). `handover` needs the lead. `resume` follows the start's takeover
rules: the lead may resume its own paused or handed-over Work; any token of the owner may resume
Work that holds nothing; a token may resume its own paused Work; anyone may take Work over once its
claim is stale or it is handed over; otherwise `claim_current`. A permitted remedy carries the exact
call: the MCP tool (none for a person), the route, and the arguments with `generation` and
`expected_updated_seq` from the read, plus the fields the caller supplies (`operation_id`, `reason`
or `summary`).

The preview of one remedy adds what it would change: state, reservation and outcome after, whether
the generation advances, who is fenced (agent and login, never a token or another owner's session),
the freed and kept paths, the affected requests and dependents, the follow-up, and whether apply
runs a fresh admission. A handover scope must lie inside the current scope.

Previews mirror the store's rules but are not authority. They do not check the participant caps; the
apply does, inside its own transaction, with the generation and `updated_seq` fences, and refuses
with nothing changed if anything moved.

### Batches

`apply_batch` runs up to 25 `work_transition` requests in order, each in its own transaction under
the same actor, and returns one outcome per item. A refused item never stops the rest; an exact
retry of the batch replays applied items through their `operation_id` and retries the others.
Refusals carry a fixed code and sentence, never the store's internal text. The shared error envelope
(#314) carries the same codes for single calls.

### Resolving before a duplicate

An MCP lead start with paths and no `work_id` first reads the owner's resumable Work over those
paths. If one exists and the start carries no request key or forge source, the start creates and
claims nothing and lists it with the resume call; `new_work: true` starts different work. A start
whose request key or forge source is that Work's own goes ahead, since the store resolves it. A
start with a different request key or forge source of its own is different work: it goes ahead
and lists that Work under `resumable_existing` with the resume call. HTTP and CLI starts are
unchanged, so older clients keep their behavior. A start refused for any reason in MCP carries
`recovery`: the inspection of the conflicting Work with the requested paths, cut in the compact
default to each item's permitted calls, the live holds and the resumable ids.

### People

The person routes take `repository`, pass the same allow-list and forge role check as a read-token
mint, and call the same functions with a person caller. In AgentSCM Hosted, a task's page offers the owner's and
an administrator's permitted transitions after a preview, sends one-item batches with the preview's
fences, and shows the outcome and its retry advice. #289's close of an orphaned request stays a
web-session route (`POST /v1/hub/session/coordination/withdraw`); when the target's lead token is gone too, the owner releases or ends the target Work, or
has another agent resume it so that route can close the request for that agent.

## 10. Working and waiting sessions in shared status

A claim follows its lead's reports: a start or a checkpoint sets `last_checkin_at`, a tool call
does not. So the claim goes stale after `CLAIM_STALE_SECONDS` for a lead that works on without
reporting, and for one that stopped to wait. Neither says the session is gone. Before shared
status (`actionable_status.rs`) calls a row quiet, it reads what the session itself did: its calls,
and the Hub's in-memory record of why it stopped (`session_waiting.rs`).

- **Still calling.** While the lead session called the Hub within the last 20 minutes (the store's
  live sessions, which the conflict and check readers already use), a stale claim reads
  `freshness: active` on the row.
- **Waiting for its person** (`awaiting_party` and `session_waiting` emission are disabled by default; otherwise for a permission prompt, a question, or the end of a turn that may have asked for something): the row is `awaiting_party`, names that person and reads `freshness: active`, from the moment the session stops. It does not set `needs_you`, because the person's `session_waiting` action asks them, 60 seconds later, and one wait counts once. Active and paused Work read this way. A reported blocker, a handover and an observed merge say more and are shown instead on the Work row. The separate `session_waiting` action still asks the person for a question or permission; routing a routine handover to an agent does not remove that action.
- **Ended its turn and asked nothing**: a finished turn is read, not answered (except that Claude
  Code and Codex are sent back once with a conflict-with-the-base note; see [hub.md](../hub.md)). The session's
  hook judges its whole last message where it is and sends only the answer. The message asked
  nothing when it is English prose or only identifiers (an id, a path, a number) and its last
  paragraph has no sentence that closes with a question mark, no offer or request in so many
  words and no sentence that opens with a request to the person. Words that only report a
  state (waiting on CI, the owner, blocked) ask nothing, since nearly every report has some;
  anything the rule cannot read counts as an ask. A hook that sends no answer
  leaves the Hub its excerpt, which decides only when it is the whole message and not its cut
  end. Where the turn asked nothing, no `session_waiting` action is listed, and the row stays
  `active`, names its lead agent and asks nobody, like a stop on background work: the session
  is there and the task is not stuck. One exception keeps a request from being hidden: when the
  Work is paused and its reported next action speaks to its person or names them or the owner,
  the row is `awaiting_party`, names that person and sets `needs_you`, since no action asks for
  it.
- **Stopped on its own background work**, which will resume it: the row stays `active` and asks
  nobody.
- **How long.** A wait for a person is believed until the session's next call or its end, for at
  most 24 hours and no longer than the agent token that reported it stays valid. A stop on
  background work is believed for 60 minutes (`IN_FLIGHT_CAP_SECONDS`), as long as a running shell
  call, because nothing shows that the background work still runs. After that the row reads from
  the claim again.
- **Unknown, never stale.** After a Hub restart that left no list of waits (the Hub died, or was
  down for 10 minutes or more), or when the Hub dropped a wait for room, a quiet
  Work whose lead session has not called since reads `freshness: unknown` with the limit
  `lead_wait_unknown`. It names nobody (unless the Hub observed its pull request open) and needs
  nobody until that session calls again, or until 24 hours after its last check-in, when no wait could still be believed. A Hub that was stopped
  leaves its waits for the process that starts next, which then knows them as before. What
  sessions reported while no Hub ran is still missing, so Work whose lead session called in the
  hour before the stop, has no wait in that list and has not called since reads unknown too.
- **Waiting on an open pull request.** Quiet or paused Work whose Hub-observed stage is
  `pull_request_open` reads `active`, names its lead agent and asks nobody. Its action says that
  the pull request is open and that the Hub observed only that, not whether its checks pass or
  anyone reviews it. Freshness and the `lead_wait_unknown` limit are unchanged. A handover, a
  reported blocker or its reassessment, a Work version change during the read, an observed merge
  and a live wait are shown instead; unavailable provider coverage (`provider_coverage_unavailable`)
  keeps the reassessment, because the stored observation may be stale. A closed or unreadable
  pull request and Work with no pull request read as before.
- **Who is asked.** A row asks a person for Work its agent reported blocked, including a handover carrying an unresolved `item.blocker`, and for reassessment of such a blocker. The handover shows the specific reported blocker. A routine handover names the lead agent and sets `needs_you: false`, regardless of merge observation. The agent decides whether to complete the Work or resume it; shared status neither infers a blocker from `next_action` prose nor completes or releases the Work. A quiet or paused row asks nobody, held or not, because holds are advisory and never block edits. A directed request to a quiet lead says its lead is not running only when its session is not live. The projection's `actionable` field still names the owner for a held pause or handover; shared status does not turn that into something the owner must do.
- **Not changed.** The store's `claim_status` and which scope overlaps are listed still follow the
  lead's reports; start admission and operational `freshness` also fold the lead session's liveness. Holds are advisory and
  never block other Work.
