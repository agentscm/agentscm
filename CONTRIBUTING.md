# Contributing

Start with the [documentation index](docs/README.md) for user and contributor guides. Small, focused pull requests are welcome; for anything large, open an issue first so we can agree on the shape.

## Set up

Users install a release binary with `curl -fsSL https://agentscm.ai/install.sh | sh` (or `npx agentscm` on Windows) (see the [README](README.md#quickstart)). To work on the code you need `git` 2.45.0 or newer and the Rust toolchain pinned in `rust-toolchain.toml` (installed by `rustup` on first use; it is also the minimum supported Rust version). The Git snapshot bridge enforces that Git minimum before it inspects a repository.

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo nextest run --locked
cargo test --locked --doc
```

Install the pinned nextest version and read the focused-validation, coverage-audit and timing instructions in [contributor testing](docs/contributor-testing.md). Use synthetic fixtures only. Some tests also run against PostgreSQL (`AGENTSCM_TEST_DATABASE_URL`) or an S3-compatible server (`AGENTSCM_TEST_S3_*`); they are skipped locally when unset. The hosted `tests` job runs them with both services. Read [STYLE.md](STYLE.md), [docs/README.md](docs/README.md) and [docs/architecture.md](docs/architecture.md) before larger changes.

## Pull requests

This repository is published from AgentSCM's development repository: each merged engine change arrives here as one commit, and nothing else writes `main`, so a pull request here is not merged directly. A maintainer who accepts one carries the change into the development repository; when it arrives here, the pull request is closed with a link to that commit.

- Work on a branch and open a pull request against `main`. Do not request reviewers; maintainers will pick it up.
- Title it `<type>[optional scope][!]: <subject>`, at most 72 characters, for example `fix: Restore Hub reconnect` or `feat(cli): Add status output`. The carried commit uses your title as its subject, and release automation reads it: `fix:` and `perf:` request a patch, `feat:` a minor, and `!` or a `BREAKING CHANGE:` footer a breaking release. Keep version numbers and `Release-As` footers out of titles and bodies.
- Fill in the template: what changed, why, how you tested it, what is not covered, and AI assistance. State unsupported behavior instead of hiding it. Do not edit `docs/roadmap.md`; add a `Roadmap:` line for each roadmap row the change affects, or `Roadmap: none`.
- Keep commit messages factual: the behavior, the reason and any limit. Do not include session links, transcripts, secrets or personal data anywhere in a commit or pull request. Signing your commits is welcome but not required.
- Before pushing, run formatting, Clippy with warnings denied and the focused tests for what changed, as in [contributor testing](docs/contributor-testing.md#focused-iteration). You do not need the full local suite: the hosted checks run it.
- Hosted checks on your pull request: `CI` jobs `static` (formatting, release metadata, Clippy) and `tests` (nextest with PostgreSQL and S3, then doctests), `Dependency audit`, `Workflow lint`, `Documentation site`, `Conventional PR title` (again when the title is edited), and `Installer` when its paths change. A first-time contributor's runs wait for maintainer approval. Hosted CI does not run the tests on macOS. Do not weaken CI, signing or branch protections in a change that is not about them.

## AI and agent assistance

AgentSCM exists to coordinate coding agents, so agent-written pull requests are welcome, with these rules:

- A named person is the author of record. They have read the whole diff, can explain it, and have run the checks. Unread bulk or autonomous sweeps are closed without review.
- Disclose assistance in the pull request template: none, assisted, or agent-authored, which tool, and what you verified yourself.
- You may add an `Assisted-by: <tool or model>` trailer to commits. Do not use `Co-authored-by` for tools; it is for people.
- A 500 or a timeout on an agent's push means the outcome is unknown: re-read the remote ref or the PR before retrying, and never force-push to recover.
- Agents never edit CI, release, signing or agent-instruction files (`AGENTS.md`, `.agents/`) without a maintainer's sign-off.
- Agent instructions for this repository are in [AGENTS.md](AGENTS.md).

## Licensing

AgentSCM is licensed under FSL-1.1-ALv2 (see LICENSE). By submitting a
contribution, you license it to DUVATL, Inc. and to every recipient of
AgentSCM under those same terms. You also grant DUVATL, Inc. a perpetual,
worldwide, non-exclusive, royalty-free, irrevocable license to distribute
your contribution under any license approved by the Open Source Initiative.
You confirm that you have the right to submit the contribution. We do not
require a separate contributor license agreement or a Signed-off-by line.

## Security and conduct

Report vulnerabilities privately as described in [SECURITY.md](SECURITY.md). Everyone taking part follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## Releases

Releases are prepared in AgentSCM's development repository, which publishes each merged engine change here as one commit and pushes the `v*` tag of a merged release. See [releasing](docs/releasing.md).
