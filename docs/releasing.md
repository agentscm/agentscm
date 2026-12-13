---
title: "Releasing"
---

# Releasing

For maintainers. Plain SemVer versions publish as normal GitHub releases and are marked Latest. Suffixed versions remain prereleases and are not marked Latest. This publication status does not change the documented product limitations. Release-plz prepares version changes in a release PR; merging that PR creates the version tag. The `v*` tag triggers artifact builds and publishing, only from the public `agentscm/agentscm` repository (the workflow skips any other repository, and build-provenance attestations need a public one). Check the complete Release workflow, including npm publication, before treating a release as installable.

## Version automation and prerequisites

Engine development and release preparation happen in AgentSCM's private development repository, which publishes each merged engine change to this repository as one commit, with its author, date and a public commit message written for it, plus an `Exported-from` trailer naming its source commit there. Nothing else writes `main` here. Release preparation runs pinned release-plz in Git-only mode with [release-plz.toml](../release-plz.toml) on a clone of this repository, so versions and the changelog come from this repository's commit subjects and tags; no crates.io publishing occurs. Fixes and performance changes request patches, features request minors, and breaking changes request a minor increment while the major version is zero, otherwise a major increment, following Cargo semantics.

Version numbers belong in manifests, changelogs, tags and release notes, never in commit subjects. Automation determines versions from Cargo and existing Git tags. It prepares `Cargo.toml`, `Cargo.lock` and `CHANGELOG.md`, then compiles [release-files](../tools/release-files.rs) to synchronize `packages/npm/package.json` without updating dependencies, and opens one release pull request at a time in the development repository. When that merges, its `chore: Prepare release` commit is published here and the AgentSCM Releases app pushes its `v<version>` tag. The tag starts the [Release workflow](../.github/workflows/release.yml), which creates the GitHub release only after its qualification jobs succeed. A release candidate runs the development repository's engine checks, not this repository's `windows`, `container` or `execution-live` workflows. Here, `container` runs when the commit is published, `execution-live` when it touches execution code, and `windows` only nightly or by hand, so dispatch `windows` on `main` before merging a release candidate. A failure in any of them after the tag is published needs a fix and a new release; before the candidate merges, see [A fix while a candidate is open](#known-release-pitfalls).

The app must be allowed to push to `main` and to create release tags under the tag ruleset, while preserving protections against tag updates and deletion. Committing a workflow does not install the app, provision its key or configure these permissions. Never put a private key or token in source or a pull request.

## Hub release qualification

The `hub-e2e` job of the [Release workflow](../.github/workflows/release.yml) runs Hub container end-to-end on the exact tagged commit, for both `default` (SQLite) and `postgres` (PostgreSQL/S3) profiles, and the GitHub release and npm publication wait for it. Its evidence directory is kept as the run's `hub-e2e-evidence` artifact. It does not run on pull requests or nightly, so routine changes skip its cold image build, and a successful PR check or attestation does not imply that it ran. A failure blocks publication of that tag: re-run a flaky failure, or fix a real one on `main` and release a new version.

To reproduce it locally, use a clean checkout of the committed candidate, Python 3, Docker with a running daemon, curl, and Docker Compose 2.24.4 or newer with `!override` support. Choose a new evidence directory outside the checkout whose parent already exists:

```sh
.github/hub-e2e.sh local-release /path/outside/checkout/new-candidate-evidence
```

The command refuses dirty candidates and existing evidence directories. It archives the committed source, builds runtime and test-seeder images once, records their immutable IDs and platforms, and runs both profiles with those exact images, unique Compose projects and ephemeral loopback ports. It removes the test projects and volumes, preserving existing Hubs. The evidence directory records the outcome: `source` binds the commit and tree; `runtime.iid`, `seed.iid` and the platform files identify the images; `build.status`, `default.status`, `postgres.status`, their logs and timestamps, and `result` record the outcome. A run passes only when all three statuses and `result` are `pass`. Do not commit raw evidence or credentials.

The build and each profile have separate 40-minute command budgets. Docker commands and their child processes are terminated on timeout; health requests have a 2-second connection and 5-second total limit. Diagnostics and Compose teardown each receive a separate 30-second allowance, and the PostgreSQL profile is still attempted after a SQLite failure or timeout. A timed-out stage records `timeout` and fails the run; interrupted execution retains incomplete evidence. If Docker cannot complete teardown within its allowance, inspect and remove the named test project manually before rerunning.

This qualifies locally built candidate images on the recorded platform only. It does not qualify published GHCR/npm artifacts, other architectures or public acquisition. Preserve the separate native-hardware, artifact, checksum and provenance requirements below.

## Prepare and publish a release

Release preparation installs the checksum-pinned GNU build of release-plz on Ubuntu. The same-version static musl build can reject an ordinary changelog header with `Template parse error: stack limit reached`. When changing the tool pin, qualify actual changelog generation on Linux, not only `--version`; preserve historical changelog entries and do not disable parser safeguards to work around this error.

1. One time, before the first tag: configure tag creation so only maintainers and AgentSCM Releases can create `v*` tags, with separate update/deletion restrictions that the app cannot bypass (the workflow cannot tell who pushed a tag); create the `npm` environment with required reviewers; on npmjs.com, add `agentscm/agentscm`, workflow `release.yml` and environment `npm` as the package's trusted publisher, with `npm publish` allowed (no token is stored); turn on immutable releases in the repository settings, so a published release's assets cannot be replaced while the `npm` job waits for approval. Also set two Actions secrets in this repository for the job that closes the tracking issue (step 2): `RELEASE_APP_PRIVATE_KEY`, the AgentSCM Releases app's private key, which must be rotated together with the development repository's copy of it, and `RELEASE_ISSUE_REPO`, the development repository's name without the owner. The app needs write access to issues on the development repository. The job fails, and the issue is closed by hand, while either secret is missing or stale.
2. Before qualifying a candidate, claim the release so two maintainers do not prepare one at once. Open (or reuse) a GitHub issue titled `Release v<version>` in the development repository as the tracking issue, then start work on it through AgentSCM: the MCP tool `agentscm_start`, or `agentscm work start` with a strict JSON request (see the [CLI reference](reference/cli.md)). Set `source` to that issue (`provider` `github`, `host`, `repository`, and `issue` as the issue number in a string such as `"123"`) and the declared paths to `Cargo.toml`, `Cargo.lock`, `packages/npm/package.json` and `CHANGELOG.md`. The MCP tool takes `task` (a one-line description), `paths` and `source`; the CLI request takes `title`, `session`, `scope` (the paths) and `source`, and rejects unknown fields. A source is matched across the whole repository, so a second agent that starts the release as lead gets a `claim_held` conflict (helpers and reviewers join instead), and overlapping declared paths produce overlap notices. The `work_id` is assigned by the Hub (`wrk_...`); do not use `request_key` to claim across maintainers, because it is looked up per owner. If someone else already holds the release, stop and coordinate with them rather than tagging. After npm publishes, the Release workflow closes the open issue titled exactly `Release v<version>` in the development repository, using a token from the release app (the one that pushes the tags) limited to issues there (not for `-dry` tags), and fails the job if that repository has no such issue in any state. The claim is a coordination step, not a lock: nothing refuses `git push origin v*` while another claim is open.
3. Update `docs/roadmap.md` in one pull request before the release PR merges. Feature pull requests do not edit it; each records its effect as `Roadmap:` lines in its body. List the pull requests merged since the previous tag, for example `gh pr list --state merged --base main --search "merged:>=<previous tag date>" --json number,title,body --limit 200`, apply every `Roadmap:` line, and check each changed row against what is merged on `main`. The roadmap pull request changes only Markdown, so its attestation runs the documentation checks without the Rust gate.
4. Review the generated release PR. Check the root Cargo manifest and lockfile, npm manifest and changelog for the intended version and known limits. Run `rustc --edition=2024 tools/release-files.rs -o /tmp/release-files` and `/tmp/release-files --check` from the repository root. Do not update unrelated dependencies. The candidate is prepared and checked in the development repository, so this repository's `windows`, `container` and `execution-live` workflows do not run on it; step 5 says how to qualify `main` before merging. The `shellcheck` and Linux npm installer jobs run only by manual dispatch; the attestation's recipe selects the matching local checks for changed paths.
5. Before merging or tagging, qualify the candidate on clean native hardware. Run the CLI and container tests on Linux amd64 and arm64. On a clean Apple Silicon Mac with isolated ports, container names and volumes, test the staged native macOS binary and locally built `linux/arm64` image through install, first quickstart, Hub health/UI, login/token/hooks, restart, no-op rerun, uninstall and reinstall with retained data. Use the installer-produced paths and checksums; do not disable provenance or checksum enforcement. Record this as local candidate qualification: public npm/GHCR acquisition and GitHub attestations can be checked only after publication. Preserve any existing Hub and its data throughout. Before merging the release PR, confirm that the latest nightly `CI` and `Windows` runs are green on current `main`, or dispatch those two workflows on `main` and wait for them. A commit whose tree is identical to one on which those runs, or a pull request's own checks including the full `Windows` job, already passed is qualified: compare `git rev-parse <commit>^{tree}` and do not run them again. They no longer run on every push to `main`, and the release candidate is frozen once open, so `main` can move past the commit the dispatched runs tested. After it merges, check that the `Container` run for the merge commit passed and that any `Execution live` run on `main` passed (it runs on a push only when its path filter matches); the nightly check above covers the other two. Also check that Dependabot, which runs in the development repository, and `cargo deny` have nothing open for the release.
6. Merge the qualified release PR through normal review and CI. The export then publishes the release commit here and pushes its version tag; do not also create the same tag manually. Confirm that the tag starts the Release workflow. The tag must equal the `Cargo.toml` version, be on `main`, and have a CHANGELOG entry, or publication fails. If automation fails, investigate and rerun the failed workflow without moving a published tag.
7. `release.yml` builds `linux/amd64` on `ubuntu-24.04` and `linux/arm64` on `ubuntu-24.04-arm`. Each image is loaded and fully exercised by `.github/docker-smoke.sh` on its native runner before any push. The exact tested children are then pushed under commit-specific staging tags, receive build-provenance and SPDX SBOM attestations, and supply immutable digests to a downstream job. That job assembles a candidate index from those two digests, asserts that it contains exactly the tested amd64 and arm64 runnable children, and only then, once every release binary has also been built and checked, creates `ghcr.io/<owner>/agentscm:<version>` and attests the index digest, so a failed image or binary build leaves nothing under the version name. Release runs are serialised across all tags. GitHub keeps only one waiting run per concurrency group, so a tag pushed while another run is queued cancels the queued run (re-run it), and a run waiting for `npm` environment approval, including a dry run, holds the queue until it is approved, rejected or cancelled. No `latest` container tag is published. The workflow creates the GitHub release and attaches qualified artifacts with notes from the CHANGELOG entry. On a retry with an existing release, it uses the existing artifact-upload path. A release publishes five binaries (Linux x86_64 and aarch64 musl, macOS arm64 and x86_64, Windows x86_64 msvc as `agentscm-x86_64-pc-windows-msvc.exe`), an attested `SHA256SUMS` (the binaries only), an attested `SHA256SUMS.sig` (signed by `.github/sign-release-sums.js` with `RELEASE_SIGNING_KEY` and verified against `RELEASE_PUBLIC_KEY_HEX` in `src/client_update.rs`) and `install.sh`, `LICENSE`, `NOTICE` and `THIRD_PARTY_NOTICES.md` (the binaries embed third-party code), and the npm package `agentscm` under the dist-tag `latest` for plain versions and `next` for prerelease versions. Every binary built on matching native hardware runs `--version`; the native Linux and macOS binaries also run `local-validation reconcile --help` and require the authenticated-fetch flag to appear. The Windows binary does not support reconciliation, and macOS x86_64 is cross-compiled on arm64, so neither runs that command. These help checks establish only that the release binary exposes the command surface; they do not perform a reconciliation, exercise GitHub credentials or prove installer provenance. The npm job remains downstream of the verified image index and GitHub release. It waits for approval on the `npm` environment; for a tag containing `-dry` it skips the publish, and for any other tag it publishes with npm trusted publishing. The job fails if npm does not accept it, so a green release always has the package published. See [install](install.md) for what users run.
8. Set the package to public once in the GHCR package settings and link it to the repository; confirm an anonymous pull works.
9. Verify the published index reports exactly `linux/amd64` and `linux/arm64`, pull and run each child on matching native hardware, and repeat the clean Apple Silicon install from the public artifacts. Verify the index attestation with `gh attestation verify oci://ghcr.io/<owner>/agentscm@<digest> --repo <owner>/agentscm --signer-workflow <owner>/agentscm/.github/workflows/release.yml --source-ref refs/tags/v<version> --deny-self-hosted-runners` (after `docker login ghcr.io` if the package is still private). Verify each child digest the same way and verify its SPDX predicate with `--predicate-type https://spdx.dev/Document/v2.3`.
10. The automated path accepts only plain SemVer package versions. The publishing workflow retains its historical suffixed dry-tag handling, but those candidates do not pass the release metadata check and are not a supported main-branch rehearsal. Extended CI qualifies native builds and runtime tests before merge; exact packaging, provenance and npm publication are still verified by the tag-triggered workflow. No fully qualified no-publication end-to-end rehearsal is implemented for this path. The Windows and macOS binaries are not code-signed or notarized; see [install](install.md).
11. A bad release is superseded by a new version, never edited: delete the tag and release only if nothing has pulled the image. To stop clients and `npx agentscm` from picking up a bad published release while a fix is prepared, follow [Halt a client rollout](#halt-a-client-rollout).

## Known release pitfalls

These have each cost a release time. Check for them before step 6.

- **A stale candidate.** The development repository prepares a release pull request only when none is open, so an open candidate can be days old and propose the wrong version. Compare its version and changelog with the commits published here since the previous tag (`gh api repos/<owner>/agentscm/compare/v<previous>...main`). If it is behind, close it and dispatch the development repository's `engine-export` workflow on `main` with no `version` input; release-plz then prepares a fresh candidate from the current commit subjects. Use the `version` input only when release-plz `update` cannot compare against the last release tag.
- **Windows is not checked on pull requests.** Engine pull requests are developed in the development repository, which has no Windows job, so this repository's `windows` workflow, which runs only nightly or by hand, is the first to compile code under `cfg(windows)`. A dependency bump that changes an API can pass every pull request check and still break the Windows build. A green nightly run counts only if its commit or tree is the current `main`; one that predates a later merge does not. Dispatch `windows` on `main` and watch that run by itself: a compile failure shows in its `check` job within minutes.
- **Verifying a Windows fix before it merges.** A macOS cross-check of the crate fails before it reaches the code, because the `ring` and `libsqlite3-sys` build scripts need a Windows C toolchain. To prove a fix on Windows before merging it, push it with a temporary workflow on a throwaway branch of the development repository that runs this repository's `windows` steps with `working-directory: engine`, then delete the branch.
- **A fix while a candidate is open.** Do not close and regenerate the candidate. Merge the fix; the export publishes it here, and the candidate, merged later, is published on top of it, so its tag contains the fix. If the fix changed `Cargo.lock`, merge `main` into the candidate branch; then add the fix's line to the candidate's `CHANGELOG.md` entry by hand. Sign both commits. Then requalify what the fix touched (for a Windows fix, dispatch `windows` on the new `main`).
- **A failure hidden while waiting.** Watch each workflow run on its own and act on a failure when it happens. Waiting on several runs in one command with their output discarded hides a failure in the first one until the slowest ends. Read a result from the run itself (`gh run view <id> --json conclusion,jobs`), not from a pipeline's exit code.

## Release gates

Whoever drives a release, person or agent, stops for a maintainer's explicit approval at three points: the candidate's version and changelog (step 4), merging the candidate (step 6, which tags and starts publishing) and the `npm` environment approval (step 7, which only a required reviewer can give). Native-hardware qualification (step 5) needs a person with the machines; an agent asks whether it is done and never reports it done itself.

## Release signing key

`RELEASE_SIGNING_KEY` (an Ed25519 PKCS#8 PEM) lives only in the `release-signing` environment
of the public repository, which deploys from `v*` tags alone; the `attest` job is its only user.
The matching public key is `RELEASE_PUBLIC_KEY_HEX` in `src/client_update.rs`. Across all five
release targets (macOS, Linux and Windows), `~/.agentscm/bin` installs auto-update and run
`agentscm update` only to releases whose `SHA256SUMS.sig` verifies against the key they were
built with.

To rotate the key, or replace a lost one: generate a new keypair, set the new PEM on the
environment, update `RELEASE_PUBLIC_KEY_HEX`, and release. Clients built with the old key
cannot verify the new release, so they stop auto-updating until the user reinstalls once with
`install.sh` or `npx agentscm`. Say so in that release's CHANGELOG entry. If the key leaked,
delete the environment secret at once, because a leaked key can sign a release that installed
clients accept.

## Halt a client rollout

If a published release `v<bad>` must be pulled from automatic client updates and new `npx agentscm`
installs while a forward fix release is prepared, run both steps:

1. Move GitHub's `Latest` release pointer off `v<bad>` and back to the last good release `v<good>` (client auto-update and `agentscm update` resolve `/releases/latest` and require a plain stable tag):

   ```sh
   gh release edit v<bad> --repo agentscm/agentscm --prerelease --latest=false && gh release edit v<good> --repo agentscm/agentscm --latest
   ```

2. Repoint npm's `latest` dist-tag to `<good>`:

   ```sh
   npm dist-tag add agentscm@<good> latest
   ```

Machines that have already upgraded to `<bad>` never auto-downgrade: client updates refuse to move `~/.agentscm/bin/agentscm` backwards. Ship a forward fix release (`v<next>`) to supersede `<bad>` on already-upgraded machines.

## Publishing identity

The release jobs require the immutable public repository ID, so a namespace rename does not
admit a fork or a repository created later under the former name. Before attesting `install.sh`
and publishing npm, `.github/pin-release-installers.js` embeds the current publishing repository,
exact version and signing workflow identity into the installers and npm repository metadata.
The current and planned organization names are allowlisted as well as the repository ID.
Historical releases, attestations and npm packages retain their original identities.

An organization rename also requires the operator to configure the exact new npm trusted
publisher (organization, repository, `release.yml`, `npm` environment and direct publish
permission) before any new release. Keep the previous publisher during qualification, then
remove it only after validating the new path. Updating source does not update npm settings,
publish a release, or prove historical attestation lookup works after a rename. Qualify an
old exact npm version with required provenance and an uncached binary after cutover; do not
turn off verification to work around a failure.

## Activating the reusable local-validation workflow

This repository's `.github/workflows/local-validation.yml` calls the reusable `.github/workflows/local-validation-reconcile.yml` at v0.2.1: the exact SemVer and the tag's full commit SHA, which must move together. A version must not be pinned before its exact npm release exists. Use these steps for each bump.

After npm publication succeeds, qualify the exact version from an empty directory and private home with `AGENTSCM_REQUIRE_PROVENANCE=1` and `AGENTSCM_TELEMETRY=off`: run `npx --yes --ignore-scripts --registry=https://registry.npmjs.org agentscm@VERSION local-validation reconcile --help` with stdin closed, then invoke `~/.agentscm/bin/agentscm-VERSION --version` directly and require the exact reported version. `npx agentscm@VERSION --version` is only the npm launcher's shortcut and does not install or verify the binary.

Only after that acquisition check and the release's required qualification should a follow-up change update the pin. Exercise a public repository first; private GitHub fetch, redirect and timeout behavior remains unqualified until it is run and recorded separately. Do not add an automatic source fallback to the reusable interface, accept a mutable tag/range, pass a PAT, GitHub App secret or OIDC input, or use `secrets: inherit`.

## Third-party software in the container image

The image is based on Debian (debian:trixie-slim, pinned by digest in the
Dockerfile) and adds Debian's `git` package. These packages are distributed
under their own licenses, including the GNU General Public License for `git`.
Each package's copyright and license file is kept in the image under
/usr/share/doc/<package>/copyright.

Source code for the Debian packages in the image is available from Debian at
https://sources.debian.org/ and https://snapshot.debian.org/ for the exact
package versions. To list them, run:

    docker run --rm --entrypoint dpkg-query ghcr.io/agentscm/agentscm:<version> -W

On request, for three years after we publish an image, we will provide the
corresponding source for its GPL-licensed components. Email
support@agentscm.ai and name the image tag and digest.

AgentSCM's own license, NOTICE and Rust dependency notices are in the image at
/usr/share/doc/agentscm/.

The release retains commit-specific `sha-<commit>-amd64`, `sha-<commit>-arm64` and `sha-<commit>-index-candidate` tags for audit and recovery. They are staging identities; consumers should use the versioned index or its digest. Registry retention must preserve every child referenced by a supported release index.
