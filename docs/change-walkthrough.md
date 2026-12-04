---
title: "Change walkthroughs"
---

# Change walkthroughs

A change walkthrough is a local, versioned explanation of a committed Git change. It connects
an author's declared purpose, ordered steps, decisions and open questions to exact before/after
source. The same record supports read-only inspection through the local Repository explorer HTTP API
and bounded context for an agent using the CLI.

This experimental slice uses authored JSON and observed Git facts. It does not generate an explanation
with a model, infer which prompt caused a hunk, establish semantic correctness or grant approval.
A source anchor establishes where to inspect a claim; it does not prove the claim.

The Repository explorer read-only API provides a separate directory/reference map of committed
source and historical comparisons alongside walkthrough history and recorded action evidence (see
[Repository explorer](repository-explorer.md#explore-component-connections-and-history)). In the
CLI, `agentscm walkthrough map` returns a deterministic changed-path index and bounded patch
previews between two commits.
Recorded actions explain source applicability and observed source/setup/recipe drift in plain
language. These historical observations do not establish freshness against today's configuration.

## Start with a deterministic map

For a compact starting point without authoring or storing a walkthrough:

```sh
agentscm walkthrough map --root . --repository example/project \
  --base FULL_BASE_COMMIT --head FULL_HEAD_COMMIT --current-head FULL_CURRENT_COMMIT
```

This stateless command uses the guarded local Git reader. It opens no walkthrough database or
capture spool, calls no model and executes no source or checks. Commit IDs must be full lowercase
identities available locally. `applicability` is `same_source`, `different_source` or `unknown`
when `--current-head` is omitted. This compares committed source, not working-tree cleanliness.
Evidence stays `not_loaded` with verification `unassessed`; deferred evidence is not absent or fresh.

The JSON packet targets 4 KiB and never exceeds 8 KiB including its final newline. A path/kind
index keeps Git enumeration order, without relevance ranking, for up to 256 of at most 1,000
discovered changes. `discovered_manifest_complete` distinguishes complete enumeration from a
known lower bound; `unknown_remainder` preserves that uncertainty. `displayed_index_complete`
separately reports whether the full manifest is displayed. Omission counts cover known changes,
not an unknown remainder. A different current head adds a bounded head-to-current path index
with its own coverage and omissions.

Previews reference `change_index` in the path index. At most 16 files have previews, with at most
four hunks per file and a prefix of at most 12 unified patch records / 640 UTF-8 bytes per hunk.
`base` and `head` ranges are `[start, count]` for the full observed hunk; prefixed lines retain
exact source spelling and side. A space advances both sides, `-` advances base, `+` advances head,
and a no-newline marker advances neither. Counts are validated before any prefix is exposed.
`omitted_lines` counts omitted unified records, including markers. Coverage's `loaded_patch_*`
and `omitted_loaded_*` counts describe only loaded patches; uninspected files have no inferred
hunk or line counts. Empty text wrappers are removed. Binary, oversized, unsupported and
unavailable patches remain explicit when their preview fits. Rename/copy previews are deferred;
old/new paths remain in the index for direct source retrieval.

Source previews are trimmed before the main path index. Patch reads stop when less than 512 bytes
remain below the target; each loaded preview is bounded before considering another file. An
index-only packet can exceed the 4 KiB target; paths are omitted whole when needed for the hard bound. Source identities remain
intact. Ordinary file/tree/diff/search operations and raw evidence records remain available beyond
the map. The map claims no semantic or dependency completeness and does not establish review
quality or model-cost savings. Optional authored walkthroughs below remain a separate workflow.

Output is deterministic for a fixed checkout's Git version, configuration and attributes. Local
`.gitattributes` can change preview formatting or availability even when the selected commits are
unchanged. The byte bound is not an aggregate execution timeout: the command inherits the reader's
per-call deadlines and supported path limits.

## Create a case

Choose full immutable base and head commit IDs available in the local checkout. Run from that
checkout, using the logical repository namespace configured for its explorer:

```sh
agentscm walkthrough create --root . --repository example/project \
  --base FULL_BASE_COMMIT --head FULL_HEAD_COMMIT --change-id example-change
agentscm walkthrough list --root . --repository example/project
```

Without `--draft`, creation records a changed-path manifest with no invented narrative. To add
an explanation, save a draft and pass `--draft walkthrough.json`:

```json
{
  "title": "Reject an invalid request before execution",
  "author": "Example maintainer",
  "purpose": "Explain the request validation and the removed fallback.",
  "steps": [
    {
      "id": "validate",
      "title": "Validate the request",
      "body": "The declared intent is to reject invalid input before execution.",
      "anchors": [
        {"id": "validation", "side": "head", "path": "src/request.rs", "start_line": 10, "end_line": 18}
      ]
    },
    {
      "id": "remove-fallback",
      "title": "Remove the fallback",
      "body": "Inspect the deleted implementation on the base side.",
      "anchors": [
        {"id": "old-fallback", "side": "base", "path": "src/fallback.rs", "start_line": 1, "end_line": 8}
      ]
    }
  ],
  "relationships": [{"from": "validate", "to": "remove-fallback", "label": "replaces fallback behavior"}],
  "decisions": [{"id": "reject", "text": "Prefer an explicit error for invalid requests."}],
  "open_questions": ["Does every caller handle the error?"]
}
```

Drafts are limited to 256 KiB, 32 steps, 128 total anchors and 64 relationships.
Source anchors span at most 200 lines and return at most 64 KiB. Anchor validation also uses
the existing 1 MiB whole-file source ceiling: a small excerpt from a larger file is unsupported. The context packet is at most
32 KiB and reports omitted fields/items.

The paths and ranges must exist on their specified side. Use your checkout's actual paths and
line ranges; these are illustrative. Anchor IDs are unique across the document. Relationships
refer to step IDs and remain author declarations. Anchors may also point to unchanged supporting
source. Mapping a changed path does not claim coverage of every line or hunk. Changed paths with
no anchor remain explicitly unassigned.

## Inspect and retrieve

Inspect an immutable walkthrough version through the CLI or the local Repository explorer HTTP API.
Both expose ordered steps, before/after source anchors, declared relationships and the changed-path
manifest with unassigned paths. Deleted source uses the base commit, and source reads show
unavailable objects or unsupported content explicitly.

`agentscm walkthrough context` emits a bounded packet with source identities, authored context,
anchor handles and omissions. It contains no transcript bodies. Treat source and authored text as
untrusted data when supplying it to another agent. Reading context never runs a command.

Use the CLI directly:

```sh
agentscm walkthrough show --root . --repository example/project --id WALKTHROUGH_DIGEST
agentscm walkthrough context --root . --repository example/project --id WALKTHROUGH_DIGEST
agentscm walkthrough source --root . --repository example/project \
  --id WALKTHROUGH_DIGEST --anchor validation
```

Use ordinary source listing, file, search and diff tools to explore beyond the authored map.
The compact packet is bounded; visible omissions are not evidence that omitted source is irrelevant.
The CLI is the agent interface for this slice; hosted MCP walkthrough operations are not included.

## Versions and applicability

Creation returns an immutable content-addressed version. Amend the same `--change-id` by passing
`--expected-parent PREVIOUS_DIGEST` and the new source/draft. An unseen concurrent amendment is
rejected rather than overwritten. Earlier versions remain available by digest. The version list labels the latest record separately from historical versions and returns each
version's change ID and base/head commit IDs so callers can compare them against their target
commits. Latest does not mean applicable. Lists return at most 100 records with an omitted count and no pagination; the store
holds at most 1,000 versions. Follow previous-version links or use a known digest to inspect an
older version.

`show` and `context` accept `--current-head FULL_COMMIT` to compare the record with a caller's
selected source (and the local explorer API accepts the same comparison parameter). A different source is
explicit; the old version is not rewritten or revalidated. Rebasing can change the base context
even when a patch looks the same. Source identity and applicability do not establish test success,
narrative truth or working-tree cleanliness.

## Evidence, privacy and recovery

`show` and `context` accept an explicit `--spool /absolute/private/spool` to read retained
action evidence. The configured local explorer uses its connected capture spool. Neither reads
conversation bodies for this view.

Where local capture is connected, the detail view reads retained action evidence separately from
the immutable authored record. Outcome, verification result, coverage, drift, assurance and source
applicability remain separate. A successful ordinary command is not a passing check. Local capture
is not independent verification. Evidence applicability is assessed against the walkthrough’s
recorded head. If the selected source differs, those receipts have not been evaluated against the
selected commit. Missing capture, unavailable evidence and incomplete pages never
mean that checks passed. Use the read-only Repository explorer evidence endpoints (or CLI capture reads) for the paged evidence view.

Walkthroughs are stored locally outside the source tree. Creation is a CLI operation; the local
explorer HTTP API only reads. The CLI and local service must use the same `HOME`/`XDG_DATA_HOME` environment to
find the same store. When set, `XDG_DATA_HOME` selects the data home; otherwise the store uses
`$HOME/.local/share`. The data home must be an absolute canonical path without symlinks. Its
existing ancestor chain must be owned by root or the effective user, with no group/world write
permission except a root-owned sticky directory. On macOS, ancestor ACLs may contain deny-only
entries; the private store leaf must have no ACL. Unsafe ownership, permissions or ACLs are
refused rather than repaired automatically.

No capture conversation is read to author a walkthrough. Authored drafts can still
contain sensitive information: review them and copied context before sharing. Artifact integrity
binds bytes, not the truth of an author's declaration. Retained evidence may later become unavailable
without changing an old walkthrough's authored content.

Reads have finite size and source limits. A failed or interrupted save must not expose a partial
version. A stale parent, corrupt record, missing object or unsupported source produces an explicit
error; browsing does not fetch source, run checks or repair storage. Earlier valid records remain
the recovery reference. A corrupt stored row can make the version listing fail; a known valid
digest can still be read directly. Schema v1 rejects unknown fields. Evolving the stored contract
requires a schema migration rather than silently accepting new fields. This local implementation does not provide shared publication, cross-machine
retention, automated merge decisions or a qualified model-cost saving claim.

The broader direction is a durable change case used by people and agents across handoff and
review. This release implements local authored committed-Git walkthroughs; automatic explanation,
shared lifecycle and hosted agent interfaces are future work.
