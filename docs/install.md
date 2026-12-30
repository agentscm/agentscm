---
title: "Install"
---

# Install

> AgentSCM is in public beta (`0.x`). Setup writes nothing to your Git repositories and hooks fail open if the Hub is unreachable. See the [changelog](../CHANGELOG.md) for release notes. Default setup connects to [AgentSCM Hosted](https://agentscm.ai/hosted/) (`https://app.agentscm.ai`), a managed Hub with a web UI.

One command sets up this computer, once, for all your projects. It installs `agentscm`, connects to
AgentSCM Hosted Hub (`https://app.agentscm.ai`) by default (or another Hub via `--hub-url` /
`AGENTSCM_HUB`), signs you in, and connects every supported coding agent it finds (11 hooked
harnesses and 7 MCP-only harnesses). It writes nothing to your repositories.

```sh
curl -fsSL https://agentscm.ai/install.sh | sh
```

On macOS and Linux you need `curl` (or `wget` with `AGENTSCM_VERSION`) and Git—no Node.js
required; quickstart adds `~/.agentscm/bin` to your `PATH`. On [Windows](#windows), `quickstart` and
`client setup` wire all 18 harnesses via `npx agentscm` in PowerShell (Node.js 18+) or a downloaded
release binary. Want to inspect your repository offline first? Run `npx agentscm collisions --worktrees`
(read-only, no account and nothing to set up).

## Choose your path

| Path | Who it is for | What to install | How it works |
|---|---|---|---|
| **PR reviewer** | Reviewers and maintainers inspecting pull requests | Nothing (zero-install) | Read the Hub's coordination and workflow commit statuses directly on the GitHub PR (org-managed local-validation summaries live in [AgentSCM Hosted](https://agentscm.ai/hosted/)). |
| **Zero-binary remote MCP** | Teammates or cloud clients without a local helper | Nothing (zero-binary) | Point the MCP client at `POST /mcp` on the Hub with OAuth 2.1 (or a Hub UI Bearer token fallback) and `?repo=owner/name`. Advice only; see [member onboarding](team-member-onboarding.md#zero-binary-remote-mcp). |
| **Guided local hooks** | Developers authoring locally with supported agents | `install.sh` / `agentscm client setup` | Installs the local helper, native hooks/plugins, and local MCP proxy for automatic pre-edit overlap notes and guardrails. |
| **Signed PR checks (Hosted)** | Teams running org-trusted signed local PR checks | [AgentSCM Hosted](https://agentscm.ai/hosted/) | Org-managed signed PR check attestation, reconciliation and device enrollment live in AgentSCM Hosted. |

## Let your coding agent set it up

Copy this prompt into Claude Code, Codex or another coding agent, in any folder. The agent installs
AgentSCM, asks you to sign in once in your own terminal to AgentSCM Hosted Hub
(`https://app.agentscm.ai`), and sets up your coding agents. To join another Hub your team already
runs, use the [team prompt](team-member-onboarding.md#or-paste-one-prompt-into-your-agent) instead.

```text wrap
Install AgentSCM on this computer for me. AgentSCM lets my coding agents, you included, see who is working on which files so they don't overwrite each other's work. Follow the steps in order. When a step fails, stop and show me the exact output; do not work around it.

Rules for the whole task:
- Do not use sudo, and do not edit configuration files by hand.
- Do not sign in for me or approve a browser page for me, and never read, print or copy a token.
- Run each command as written. If a command or flag is refused, show me the error instead of trying a different one.

1. Check this computer and tell me the result of each:
   - It runs macOS or Linux (on Windows, stop and ask me to run `npx agentscm` in PowerShell to sign in to `https://app.agentscm.ai` and set up my coding agents, or `npx agentscm --hub-url URL` for another Hub).
   - `curl --version` prints a version.
   - `git --version` prints a version.
   If any check fails, tell me what to install and stop.

2. Run `curl -fsSL https://agentscm.ai/install.sh | sh -s -- --yes --hub skip --no-agents` to install and verify `~/.agentscm/bin/agentscm` without starting a browser sign-in without a terminal.

3. Ask me to run `~/.agentscm/bin/agentscm login` (or `~/.agentscm/bin/agentscm quickstart`) in my own terminal to sign in to AgentSCM Hosted Hub (`https://app.agentscm.ai`) in my browser, and wait until I tell you I have signed in.

4. Once I am signed in, run `~/.agentscm/bin/agentscm quickstart --yes` so quickstart uses my saved `https://app.agentscm.ai` sign-in to set up every detected coding agent on this computer (and connect this checkout if we are inside a repository).

5. When it finishes, show me its summary, including any agent it could not set up. Then tell me to fully quit and reopen my coding agents, and in Codex to run `/hooks` once and trust the AgentSCM hooks. After that, inside any repository, I can ask an agent: "Get started with AgentSCM".

To undo everything later, run `agentscm uninstall`.
```

Without a terminal, `quickstart --yes` skips browser sign-in until a session is saved: the prompt
installs the verified binary first, has you sign in once in your terminal with `agentscm login`
(default: `https://app.agentscm.ai`), and then finishes agent setup with `quickstart --yes`
(see [other flags](setup-guide.md#other-flags)).

## Set up this computer

`curl -fsSL https://agentscm.ai/install.sh | sh` (or `agentscm quickstart`, or `npx agentscm`)
connects this computer to AgentSCM Hosted Hub (`https://app.agentscm.ai`) by default (after checking
for an existing checkout connection, `AGENTSCM_HUB`, or a single saved Hub session), signs you in
through your browser, and sets up every coding agent it finds. To sign in directly without running
agent setup, run `agentscm login` (defaults to `AGENTSCM_HUB`, then `https://app.agentscm.ai`; pass
`--hub-url URL` for another Hub). Quickstart does not ask more questions while it configures agents,
though each agent host may show its own trust prompts. See the [guided setup](setup-guide.md) for
the full flow.

In builds that include the local Hub server (`hub-server` feature), passing `--local` runs a managed
Hub on this computer instead (opening a page on first run to create and install a GitHub App, then
making `--github-login` the administrator). When you run `--local` in a checkout whose GitHub origin belongs to an organization, quickstart asks GitHub to confirm the organization and suggests it as the App owner. A configured App owner takes precedence, and you can change the owner on the setup page. If GitHub cannot confirm the organization, the page uses its configured or personal default. Thin-CLI builds without `hub-server` omit local Hub startup and direct `--local` to `agentscm login` and `https://app.agentscm.ai`.

The managed native Hub serves setup, sign-in and coordination APIs; the self-hosted engine serves one read-only local page on a loopback Hub and no other web interface (for the full web UI, see [AgentSCM Hosted](https://agentscm.ai)).

To join another Hub that already runs, pass `--hub-url` (or set `AGENTSCM_HUB`), or use
`agentscm login` + `agentscm client setup` once installed. Either flow signs you in through your
browser:

```sh
curl -fsSL https://agentscm.ai/install.sh | sh -s -- --hub-url https://hub.example.com
agentscm login --hub-url https://hub.example.com && agentscm client setup --agent claude
```

With Node.js 18+, `npx agentscm --hub-url https://hub.example.com` runs the same setup. Quickstart
finds all 18 supported harnesses (11 hooked: Claude Code, Codex, Cursor, GitHub Copilot, Gemini CLI,
Factory Droid, Qwen Code, Junie CLI, Crush, Grok Build's terminal app, Antigravity; 7 MCP-only:
Windsurf, Cline, Roo Code, OpenCode, Amp, Orca, T3 Code) and sets each one
up for all your projects, so a fresh clone works with no further setup. Nothing is written to
your repositories. It asks no question while it sets up the agents.

When it finishes:

1. Fully quit and reopen your agents.
2. Ask one of them, in a repository, "Get started with AgentSCM".
3. In Codex, run `/hooks` once and trust the AgentSCM hooks. Gemini CLI and Cursor may also ask you
   to trust the folder or enable the MCP server.

Undo it all with `agentscm uninstall`.

These options are shown in `agentscm quickstart --help`:

| Flag | Meaning |
| --- | --- |
| `--hub local\|existing\|skip\|URL` | Choose a local Hub (`hub-server` builds), an existing Hub, skip live warnings, or pass the Hub URL directly. |
| `--hub-url URL` | Join the Hub at URL (default: `AGENTSCM_HUB`, a single saved Hub, or `https://app.agentscm.ai`). |
| `--local` | Run a Hub on this computer (`hub-server` builds; same as `--hub local`). |
| `--hub-runtime native\|docker` | Choose the local Hub runtime (`hub-server` builds: `native` on Apple Silicon macOS, or `docker`). |
| `--github-login LOGIN` | Your GitHub login, to make you the local Hub's administrator (`hub-server` builds). |
| `--yes` | Take the recommended answers; never ask. |
| `--only AGENT` | Set up only this agent (`claude`, `codex`, `cursor`, `copilot`, `gemini`, `droid`, `qwen`, `junie`, `crush`, `grok`, `antigravity`, `windsurf`, `cline`, `roo`, `opencode`, `amp`, `orca`, or `t3code`, repeatable). |
| `--no-modify-path` | Do not add `~/.agentscm/bin` to your shell startup file (macOS/Linux). |
| `--dry-run` | Print what it would do and write nothing. |
| `--json` | Print one JSON result on stdout and progress on stderr (not on Windows). |

Other flags (`--agent`, `--no-agents`, `--init` and others) still parse and are
documented in the [setup guide](setup-guide.md#other-flags).

To try agents against a Hub on this computer without a GitHub App or any forge sign-in, see
agent tokens for a local Hub without a forge.

### Hosted beta feedback

On a Hub where you accepted beta enrollment, local Claude Code, Codex, Cursor, GitHub Copilot and Gemini CLI startup hooks can offer the parent agent an optional short product report after completed Work. The Hub checks current enrollment, access and the completed Work's lead before accepting it. Ordinary installation does not enroll you or turn on CLI telemetry. Other agents and Windows do not have this feedback adapter.

Feedback needs Python 3.10 or later on `PATH`; it silently skips unavailable connections, known helpers and ineligible reporters, without changing task completion. It reads no transcripts, makes no model call and keeps no retry queue. Reports are not anonymous; omit secrets, personal data and customer details. Helpers without host markers are instructed to skip; this is not a security boundary. An installed hook is not live host qualification: verify delivery and one genuine accepted report on the selected host/model before relying on collection. Migrate separately installed feedback hooks before using the bundled adapter, preserving their other context hooks and immutable files used by active sessions, then restart your agents.

Before downgrading to a release without this adapter, remove only the startup-hook entries whose commands invoke `feedback start --client` from Cursor's `.cursor/hooks.json`, Gemini's `.gemini/settings.json` and Copilot's `hooks/agentscm-client.json` in its user configuration directory (`COPILOT_HOME`, or `.copilot` under your home directory). Check any checkout-scoped copies too. Keep every other hook. Restore the prior Claude Code and Codex plugin bundles through their normal setup, then restart affected sessions; retain immutable bundles while an active session uses them. An older binary cannot execute these feedback commands or recognize them for removal.

### Deploy a Hub for a team

Deploying a Hub on a server is self-managed. Ask your coding
agent to follow self-hosted team Hub setup with you, or use [AgentSCM Hosted](https://agentscm.ai) for a managed Hub with a web UI. Then everyone joins with `--hub-url`.

Flags shown by `agentscm quickstart --help` (`agentscm --help` prints the program's own
command list instead; `install.sh --help` shows these flags):

| Flag | What it does |
|---|---|
| `--hub local\|existing\|skip\|URL` | How to get live warnings: `local` (`hub-server` builds), `existing`, `skip`, or the Hub's URL. |
| `--hub-url URL` | Connect to the Hub at URL (default: `AGENTSCM_HUB`, a single saved Hub, or `https://app.agentscm.ai`). |
| `--local` | Run a Hub on this computer (`hub-server` builds; same as `--hub local`). |
| `--hub-runtime native\|docker` | Local Hub runtime (`hub-server` builds: `native` on Apple Silicon macOS, or `docker`). |
| `--github-login LOGIN` | Your GitHub login, to make you the local Hub's administrator (`hub-server` builds). |
| `--yes` | Answer every question with the recommended choice (needed without a terminal). |
| `--only AGENT` | Set up this coding agent (any of the 18 hooked or MCP-only names above); repeat for more. Default: every detected agent. |
| `--no-modify-path` | Do not add `~/.agentscm/bin` to your shell startup file (macOS/Linux). |
| `--dry-run` | Print what would be written and stop without writing. |
| `--json` | Print one JSON object on stdout when done (`agents.installed`, `agents.skipped`, `agents.needs_user`, `hub`, `hub_up`, `signed_in`); the progress text goes to stderr. Not on Windows. |

These flags still work but are hidden from help: `--hosted`, `--agent` (the same as `--only`), `--hub-port`, `--hub-project`, `--agent-token-file`, `--slack-config-file`, `--provider`, `--no-agents`, `--no-collisions` and `--init`. The rest of this page still uses them.

### If you are an agent installing AgentSCM for someone

Follow the [prompt above](#let-your-coding-agent-set-it-up) to install AgentSCM and connect their computer to AgentSCM Hosted Hub (`https://app.agentscm.ai`). To
join another Hub, run `agentscm quickstart --yes --json --hub-url URL` (or `curl -fsSL https://agentscm.ai/install.sh | sh -s -- --yes --json --hub-url URL`; with Node.js 18+, `npx agentscm@<version> --yes --json --hub-url URL`) in their terminal.
When it needs a sign-in it prints a link; show the link to the person and wait for them to finish.
Then tell them to fully quit and reopen their agents, and, for Codex, to run `/hooks` and trust the
AgentSCM hooks. Do not set up a Hub or sign in for them without being asked.

## Versions and upgrades

Choose a version from [Releases](https://github.com/agentscm/agentscm/releases); the header of this
site shows the latest one. In the examples below, replace `<version>` with that version without its
leading `v`. From `0.20.0` onward, public releases ship thin-CLI binaries and the `agentscm` npm
package (no public `ghcr.io/agentscm/agentscm` container image). Keep the selected release version
pinned when you need a reproducible install.

These docs follow the `main` branch, so a command described here may not be in a published binary
yet. Use the documentation at the matching release tag when working with an older release.

Stable releases installed in `~/.agentscm/bin` (`%USERPROFILE%\.agentscm\bin` on Windows) check GitHub Releases automatically for a newer plain stable SemVer release, verify `SHA256SUMS.sig` with Ed25519 against the compiled-in release public key plus the binary SHA-256 checksum, and update `~/.agentscm/bin`: every 6 hours while the Unix resident runs, or every 24 hours via a detached background check triggered by CLI and `client mcp` activity when no resident is active. Native installer and package-manager locations (`/Applications/AgentSCM.app/Contents/MacOS/agentscm`, `/opt/homebrew/bin/agentscm`, `/usr/local/bin/agentscm`, `C:\Program Files\AgentSCM\agentscm.exe`, and WinGet package paths) skip binary self-replacement and refresh user-scope agent integrations in place when upgraded through their installer or package manager. Other executables outside `~/.agentscm/bin` (such as source builds) and development or commit builds (`+dev`, `+<commit>`) skip self-updates; to move one to the latest stable release, rerun the `install.sh` one-liner (`npx agentscm` on Windows). Run `agentscm update` to check and update immediately. Disable automatic checks for one environment with `AGENTSCM_NO_AUTO_UPDATE=1`, or persist the preference with `agentscm client service auto-update off` (`on` re-enables it).

Replacing the AgentSCM executable alone leaves installed plugins and agent configuration in place. On macOS and Linux, automatic updates and `agentscm update` refresh installed user-scope agent integrations once per version (recording `refreshed_version` and any `manual_attention` items such as Codex `/hooks` trust changes or CLI errors). A full quickstart also refreshes the integrations it sets up. For checkout-scoped setups or any `manual_attention` item, refresh one agent with `agentscm client setup --agent AGENT` in a connected checkout, using one of the 18 agent names above (or `mcp`).

Fully quit and reopen the agent after setup and follow any host trust prompts. After an update, `agentscm client mcp` started from `~/.agentscm/bin` reloads its server from the new binary between calls, so open sessions need no restart; only proxies from releases before that reload surface a once-per-session restart notice and need the agent reopened once. On macOS and Linux, the Claude Code startup hook warns when automatic refresh recorded an error or has not yet refreshed an older user-scope AgentSCM plugin.

The installed `agentscm client mcp` proxy hosts a local hook relay with its own HTTPS pool, and
when no relay answers, a hook from `~/.agentscm/bin` (`%USERPROFILE%\.agentscm\bin` on Windows) starts an on-demand daemon that hosts one over a Unix socket or Windows named pipe; no
setup step is needed. See hook transport for matching rules and limits.

On macOS (LaunchAgent) and Linux (`systemd --user`), verified installer setup also manages a deterministic
resident using the same native executable. It retries native reports (Unix journal only), observes qualified exits and refreshes declared
dependencies, without running a model or starting agents. Native hook waiters
remain responsible for delivery. `agentscm client service stop` persists a stopped choice;
`start` enables it explicitly, and `status` reports installed/running version differences and recovery.
Installing a new version outside auto-update does not replace an already running resident: rerun setup/quickstart
for the handoff. Source/manual setup does not newly enable startup; use `client service start`
explicitly on macOS or Linux, or `client run` in a Unix foreground session. Managed login startup is
Unix-only; Windows keeps next-call behavior and on-demand named-pipe `hook_relay`. See [computer controls](connect-this-computer.md).

`agentscm quickstart`, `agentscm login`, and `agentscm client setup` configure coding agents on
macOS, Linux, and Windows, connecting to AgentSCM Hosted (`https://app.agentscm.ai`) by default
(or another Hub via `--hub-url` / `AGENTSCM_HUB`). See the [platform details](#platforms).

A Hub configured with `AGENTSCM_MIN_CLIENT_VERSION` refuses authenticated MCP and hook requests
from older `agentscm` builds with HTTP 426 `client_upgrade_required` and directs the session to
run `agentscm update` and restart. Edit hooks still fail open—they exit `0` without blocking
edits—while surfacing the `agentscm update` upgrade note, and `agentscm client mcp` answers
`initialize` and `tools/list` locally while returning the upgrade refusal on `tools/call` until
the updated binary is loaded.

## Ways to get the program

`install.sh` (macOS and Linux) and `npx agentscm` (Node.js 18+ convenience alias, including Windows PowerShell) download the release binary, check it, keep it in `~/.agentscm/bin` (`%USERPROFILE%\.agentscm\bin` on Windows) and start the setup (`agentscm quickstart`). `install.sh` passes the same flags: `curl -fsSL https://agentscm.ai/install.sh | sh -s -- --hub-url URL`.

GitHub Releases also attach native installer packages (`AgentSCM-<version>-macos-arm64.{dmg,pkg}`, `AgentSCM-<version>-macos-x86_64.{dmg,pkg}`, and `AgentSCM-<version>-windows-x86_64.msi`), a separate `INSTALLER_SHA256SUMS` checksum manifest, and a rendered Homebrew/Winget manifest archive (`AgentSCM-<version>-package-manifests.tar.gz`); see [Native installers (macOS and Windows)](#native-installers-macos-and-windows) for current signing and external tap publication status.

The download and verification steps do not send product telemetry. After verification, the installers invoke the binary to record one installation indicator only when telemetry was already configured and permitted for this user. Pass `--no-telemetry`, set `AGENTSCM_TELEMETRY=off`, or set `DO_NOT_TRACK=1` before installing to suppress it. The [telemetry controls](telemetry.md) say how to turn it on. No event can be sent until an HTTPS endpoint and data-handling profile are configured.

## Shell script

```sh
curl -fsSL https://agentscm.ai/install.sh | sh
```

`install.sh` is POSIX shell only (macOS and Linux; no Node.js required). Both `https://agentscm.ai/install.sh` and `engine/install.sh` run from a clone resolve the latest plain stable SemVer release automatically via `curl`; set `AGENTSCM_VERSION=<version>` to install a specific release or when using `wget`. The `install.sh` attached to a GitHub release stays pinned to that release and rejects another `AGENTSCM_VERSION`. When piped, it reads prompts from `/dev/tty`. For a historical version, use its own release script or matching source tag; the current source trusts only its configured publishing namespace. On Windows, use `npx agentscm` in PowerShell or download the release binary manually.

## npx

```sh
npx agentscm            # setup guide (https://app.agentscm.ai by default); flags go to `agentscm quickstart`
npx agentscm login      # sign in directly to https://app.agentscm.ai (or `--hub-url URL`)
npx agentscm uninstall  # any other subcommand is passed through as given
```

Secondary Node.js convenience alias (needs Node 18 or later; no package dependencies or install scripts). Useful on systems that already use Node, for one-off commands, or in Windows PowerShell:

```powershell
npx agentscm
```

See [Windows](#windows) for what the Windows build supports.

## Native installers (macOS and Windows)

The release workflow builds native installer assets from the verified thin-CLI release binaries and records their SHA-256 digests in `INSTALLER_SHA256SUMS` (keeping `SHA256SUMS` strictly limited to the five `agentscm-<target>` / `.exe` CLI binaries):

- **macOS (`.pkg` and `.dmg`, `arm64` and `x86_64`, macOS 13 Ventura or later):** packages `/Applications/AgentSCM.app` (`dev.agentscm.sentinel`), bundling the menu bar Sentinel app, the `agentscm` CLI at `/Applications/AgentSCM.app/Contents/MacOS/agentscm`, and the `agentscm://` URL handler. The `.pkg` installer places `/Applications/AgentSCM.app` and creates `/usr/local/bin/agentscm -> /Applications/AgentSCM.app/Contents/MacOS/agentscm` without editing `~/.zshrc` or other user shell files (leaving any unmanaged `/usr/local/bin/agentscm` untouched). Managed macOS deployments can set an HTTPS `HubURL` string key in `/Library/Managed Preferences/dev.agentscm.sentinel.plist` (or `/Library/Preferences/dev.agentscm.sentinel.plist`) to preconfigure Sentinel's default Hub and Connect Hub flow as well as `agentscm://` MDM origin trust.
- **Migrating from `~/.agentscm/bin` on macOS:** if you previously installed via `install.sh` or `npx agentscm`, remove the older standalone binaries with `rm -f "$HOME/.agentscm/bin/agentscm" "$HOME/.agentscm/bin/agentscm-"*` so your `PATH` and the menu bar Sentinel resolve `/Applications/AgentSCM.app/Contents/MacOS/agentscm` without binary-mismatch warnings (`agentscm uninstall` removes shared checkout connections and user-scope hooks as well as the standalone binary, so do not run it if you want `AgentSCM.app` to keep your existing setup).
- **Windows (`.msi`, `x86_64`):** CLI-only WiX installer (`AgentSCM-<version>-windows-x86_64.msi`) that installs `C:\Program Files\AgentSCM\agentscm.exe`, adds `C:\Program Files\AgentSCM` to Machine `PATH`, adds a Start Menu CLI shortcut, and registers the `agentscm://` URL protocol (`"C:\Program Files\AgentSCM\agentscm.exe" client connect-uri "%1"`). No Windows system-tray GUI is included.
- **Package-manager manifests (`AgentSCM-<version>-package-manifests.tar.gz`):** each release renders deterministic Homebrew (`homebrew/Casks/agentscm.rb`, `homebrew/Formula/agentscm.rb`) and Winget 1.6.0 (`winget/AgentSCM.AgentSCM.{yaml,installer.yaml,locale.en-US.yaml}`) manifests from `SHA256SUMS` and `INSTALLER_SHA256SUMS`.
- **Signing and channel status:** live Apple Developer ID code-signing/notarization, Windows Authenticode certificate signing, and external publication to a public Homebrew tap or `microsoft/winget-pkgs` are gated on operator credential and repository provisioning. Until live signing credentials are configured in the release environment, browser-downloaded `.dmg`/`.pkg`/`.msi` packages are ad-hoc/unsigned and trigger the OS prompts described in [Downloaded in a browser](#downloaded-in-a-browser), and rendered Homebrew/Winget manifests are attached to the GitHub release rather than pushed automatically to external package repositories.

## Docker

Thin-CLI releases (`0.20.0` and later) publish standalone CLI binaries and the `agentscm` npm
package only; they do not publish a public `ghcr.io/agentscm/agentscm` container image or public
Rust source. To use a managed Hub without running containers, connect to
[AgentSCM Hosted](https://agentscm.ai) (`https://app.agentscm.ai`), or pass `--hub-url` to connect
to an existing Hub.

## What is verified

- Checksum, always. `npx agentscm` checks the binary against checksums shipped inside the npm package, which is published with npm provenance. Those checksums are written in the release workflow from the build artifacts and attested with them, never copied from the GitHub release, so a release asset replaced after publication does not match them. `install.sh` fetches `SHA256SUMS` from the same release as the binary, so without `gh` it catches corruption but does not prove authenticity.
- Build provenance, only when the GitHub CLI (`gh`) is installed and signed in (`gh auth status` succeeds). The binary must be attested by this repository's `release.yml` for the matching tag, or it is deleted and not run. If `gh` is missing or not signed in, the installer says why and that it checked the checksum only.
- To make a missing or signed-out `gh` an error, set `AGENTSCM_REQUIRE_PROVENANCE=1`.

Successful installer verification prints one summary line. `npx agentscm` prints its notice and
that line only when it first downloads a version, and never before `--help`; later runs start
AgentSCM directly. To see them on every run, with the verification command's details, set
`AGENTSCM_INSTALL_VERBOSE=1`. Verification failures always show
diagnostics and stop installation.

Each newly published npm wrapper and release script pins its download repository and sole
expected signing workflow to the repository that published that release. An organization rename
does not rewrite historical attestations or already published npm versions. Verification failures
remain fatal when `gh` is available; a download redirect alone does not establish provenance.
Set `GH_HOST=github.com` when using an immutable historical npm wrapper or shell script;
new source host pins cannot change those published installers.

Checks run before anything is installed or linked.

## Where files go

On Linux and macOS, `~/.agentscm/bin/agentscm-<version>` is the binary, and `~/.agentscm/bin/agentscm` is a symlink to the latest installed one. When quickstart copies a build that is not a release, the file is named `agentscm-<version>+<commit>` for a release-profile build from a Git checkout (`cargo build --release`), or `agentscm-<version>+dev` for a debug build, which does not embed its commit unless `AGENTSCM_BUILD_COMMIT` is set. Either way it never takes or collides with a release's file; quickstart replaces an older build with the same name (so debug builds of different commits replace each other) but never a release file.

On Windows, `%USERPROFILE%\.agentscm\bin\agentscm-<version>.exe` is the binary, and `agentscm.exe` in the same directory is a copy of the latest installed one, not a symlink (symlinks need extra privileges on Windows). If `agentscm.exe` is running when you install a newer version, it cannot be replaced; the installer warns, keeps the old copy and runs the new versioned binary.

On macOS and Linux, when `~/.agentscm/bin` is not already on `PATH`, quickstart detects your shell from `$SHELL` (`zsh` → `~/.zshrc`, `bash` → `~/.bashrc` or `~/.bash_profile`, `fish` → `~/.config/fish/config.fish`, fallback `~/.profile`) and asks to append one idempotent `# agentscm`-marked line (with `--yes` it adds it automatically; pass `--no-modify-path` to skip editing shell startup files). Whenever `~/.agentscm/bin` is not yet in the current terminal's `PATH`, quickstart also prints the immediate `export PATH="$HOME/.agentscm/bin:$PATH"` (or `fish_add_path`) command so `agentscm` works right away without reopening the terminal. `agentscm uninstall` removes only the `# agentscm`-marked line from any recorded startup file, preserving unrelated lines and permissions. You can also keep using `npx agentscm <subcommand>`.

Remove them with `agentscm uninstall`. It leaves `~/.config/agentscm` (or `$XDG_CONFIG_HOME/agentscm`)
with empty `.lock` files and a `connections.json` that lists no connections. The lock files stay on
purpose: AgentSCM commands coordinate through them, and removing one while another command runs
could let two commands change the same files at once. The folder can also keep `telemetry.json`
(your telemetry choice and an installation id), `hook-notes/` markers, an empty `tokens/` folder
and, after an older `agentscm open`, `front-door/` (run `agentscm open --stop` first). Setup, authentication, sharing
controls and recovery are in the CLI.
To remove everything,
delete the folder when no AgentSCM command is running.

Earlier `0.x` versions on macOS had an older user-home launcher (`~/Applications/AgentSCM.app`) and
Start at Login entry (`~/Library/LaunchAgents/com.counterbranch.agentscm.tray.plist`). `agentscm uninstall`,
`agentscm tray`, and `agentscm quickstart` clean up those legacy `~/Applications` / `com.counterbranch`
entries without touching a system `/Applications/AgentSCM.app` (`dev.agentscm.sentinel`) installed from a
`.pkg` or `.dmg`.

For an optional Slack app in your own workspace, follow Slack setup. The same preparation commands support an installation agent, the official Slack CLI and manual app settings. A prepared private bundle can be supplied to `quickstart --hub local --slack-config-file ABSOLUTE_PATH`; installing the AgentSCM binary alone does not connect Slack.

## Coding agents in every project

Quickstart (and `agentscm client setup --agent AGENT`) installs AgentSCM for your user account, so
the agent's start-up check runs in every project, including a fresh clone. It contacts a Hub only
in a checkout connected to one, and a checkout is connected automatically the first time an agent
starts in it.

Setup installs nothing into the repository: hooks, MCP entries, tokens and the Hub URL live in your
user account and `~/.config/agentscm`, so `git status` stays clean, which matters on a public
repository. Committable instruction files, which name no Hub, come only from the `init-repo`
change: `agentscm init-repo` writes it, `client setup` and `client connect` preview it in a terminal
and write it only on a yes, and quickstart only reports it unless you pass `--init`.
For Claude Code, setup also allows the AgentSCM tools in `~/.claude/settings.json`, so the agent
does not stop to ask before each call.

| Agent | Hooks | MCP server | Coordination skill |
|---|---|---|---|
| Claude Code | user-scope plugin | in the plugin | in the plugin |
| Codex | user-scope plugin | `$CODEX_HOME/config.toml` (`~/.codex`) | in the plugin |
| Cursor | `~/.cursor/hooks.json` | `~/.cursor/mcp.json` | `~/.cursor/skills/coordinate-edits/` |
| Gemini CLI | `~/.gemini/settings.json` | `~/.gemini/settings.json` | `~/.gemini/skills/coordinate-edits/` |
| GitHub Copilot | `$COPILOT_HOME/hooks/agentscm-client.json` (`~/.copilot`) | `$COPILOT_HOME/mcp-config.json` | `$COPILOT_HOME/skills/coordinate-edits/` |
| Factory Droid | `~/.factory/hooks.json` | `~/.factory/mcp.json` | `~/.factory/skills/coordinate-edits/` |
| Qwen Code | `$QWEN_HOME/settings.json` (`~/.qwen`) | `$QWEN_HOME/settings.json` | `$QWEN_HOME/skills/coordinate-edits/` |
| Junie CLI | `~/.junie/config.json` | `~/.junie/mcp/mcp.json` | `~/.junie/skills/coordinate-edits/` |
| Crush | `crush.json` in `$CRUSH_GLOBAL_CONFIG`, else `$XDG_CONFIG_HOME/crush` (`~/.config/crush`) | the same `crush.json`, under `mcp` | `skills/coordinate-edits/` in that folder |
| Grok Build (terminal) | `$GROK_HOME/hooks/agentscm.json` (`~/.grok`) | `$GROK_HOME/config.toml`, in a marked block | `$GROK_HOME/skills/coordinate-edits/` |
| Antigravity | the `agentscm` hook set in `~/.gemini/config/hooks.json` | `~/.gemini/config/mcp_config.json` | `~/.gemini/config/skills/coordinate-edits/` |

Factory Droid, Qwen Code, Junie CLI, Crush, Grok Build's terminal app `grok`, Antigravity, and the 7 MCP-only harnesses (`windsurf`, `cline`, `roo`, `opencode`, `amp`, `orca`, `t3code`, which get user-scope MCP and skills without hooks) are set up for all your projects only:
`client setup --checkout-only` refuses them. Droid stops reading the hooks in
`~/.factory/settings.json` once `~/.factory/hooks.json` exists, so setup refuses to create that
file while `settings.json` has hooks; move them into `hooks.json` first. Junie CLI runs hooks
only in its Early Access build. Crush also reads a `crushrc` file; setup writes only `crush.json`. `grok` also runs the hooks in
Claude Code's and Cursor's hook files; AgentSCM's own Claude Code and Cursor hooks do nothing when
`grok` runs them, so its sessions are reported once.

In a shared file, setup changes only AgentSCM's own entries: the `agentscm` MCP server, hooks
that run `agentscm hook AGENT --client-connection`, and the block between
`# agentscm:client-begin` and `# agentscm:client-end` in Codex's `config.toml`. Everything else is
kept, with the same values, though a JSON file is rewritten with its keys in sorted order. It
refuses a file that already has an `agentscm` entry it did not write. A file that is a link, into
a dotfiles repository say, is written through, not replaced.

The MCP server finds the checkout from the directory the agent starts it in (Cursor: from
`${workspaceFolder}`). In a checkout that is not connected it offers no tools and answers without
contacting anything.

The agents' own approvals still apply: Codex asks you to trust new or changed hooks in `/hooks`,
Gemini CLI skips settings hooks and MCP servers in a folder you have not trusted, and Cursor asks
to enable a new MCP server. Fully quit and reopen each agent after setup so it loads the new
hooks.

Setup wires only the agents it finds, or is told to set up, when it runs. A coding agent you
install afterwards has no AgentSCM hooks until you set it up. Two things find it:

- Running `agentscm quickstart` (or `npx agentscm`) again sets up every agent it finds, the new
  one included.
- `agentscm client check` and `agentscm client setup`, run in a connected checkout, end with one
  line for each installed agent that has no setup:

  ```text
  Gemini CLI is installed on this computer and no AgentSCM setup was found for it, so its edits may not be coordinated. Run `agentscm client setup --agent gemini` in this checkout (safe to run again), then restart it.
  ```

An agent counts as installed when its program is on `PATH` (`claude`, `codex`, `cursor` or
`cursor-agent`, `copilot`, `gemini`, `droid`, `qwen`, `junie`, `crush`, `grok`, `agy`) or, for every agent but
Claude Code, Codex and `grok` (Grok Build's desktop app makes `~/.grok` too), when its configuration directory exists (`~/.cursor`, `$COPILOT_HOME` or
`~/.copilot`, `~/.gemini/settings.json` or `~/.gemini` without Antigravity-only subfolders, `~/.factory`, `$QWEN_HOME` or `~/.qwen`, `~/.junie`, the Crush folder
above, `~/.gemini/config`, `~/.gemini/jetski` or `~/.gemini/antigravity`). No
hook reports it at session start, so nothing tells you until you run one of those commands.

For GitHub Copilot, the two user files above are the ones both Copilot CLI and VS Code's Copilot
sessions read: VS Code documents `$COPILOT_HOME/mcp-config.json` (`~/.copilot/mcp-config.json`)
as the user configuration its Copilot sessions read directly
([MCP configuration reference](https://code.visualstudio.com/docs/agents/reference/mcp-configuration))
and `$COPILOT_HOME/hooks/` (`~/.copilot/hooks/`) as where user hook files go
([agent hooks](https://code.visualstudio.com/docs/copilot/customization/hooks), in preview).
Setup therefore writes no `mcp.json` into a VS Code profile: VS Code forwards the servers in that
file to the same sessions, so an entry there would start AgentSCM's server a second time. What
VS Code's older Local sessions read was not established, so treat them as not set up by the
default scope. All of this was read from VS Code's documentation on 2026-11-09 and not run in
VS Code.

`agentscm client remove` and `agentscm uninstall` take the user-scope entries out once no other
connected checkout uses that agent. MCP-only agents are not recorded per checkout, so `client
remove` takes their entries out only with the last connection, including entries a `quickstart`
for all your projects added. The `--checkout-only` flag, which writes the entries into a
checkout instead, is for special cases; see [member onboarding](team-member-onboarding.md).

Agents without native setup (for example Kiro and Aider) use `--agent mcp` or manual recipes;
[other agents](agents.md#other-agents) says what each supports.

## Platforms

Linux and macOS, x86_64 and arm64. Linux binaries are static (musl). Windows, x86_64 only (see [Windows](#windows)); Windows on arm64 may run the x64 binary under emulation, which is untested.

The CLI platform and the managed local Hub runtime are separate. Quickstart connects to AgentSCM Hosted Hub (`https://app.agentscm.ai`) by default on every platform, or to an existing remote Hub via `--hub-url`. In `hub-server` builds, `quickstart --local` runs a native user service on Apple Silicon macOS or an explicitly selected Docker Hub with an operator-supplied image. See the [setup guide](setup-guide.md).

## Windows

The Windows binary (`x86_64-pc-windows-msvc`) is statically linked to the C runtime, so it needs no Visual C++ redistributable. Install it with `npx agentscm` in PowerShell, via the CLI-only `AgentSCM-<version>-windows-x86_64.msi` installer (`C:\Program Files\AgentSCM\agentscm.exe` + Machine `PATH` + `agentscm://` protocol registration), or download the standalone `.exe` by hand as described below (`install.sh` is POSIX shell only).

`agentscm login`, `agentscm quickstart`, `agentscm client setup` / `connect` / `check` / `doctor` / `status` / `mcp` / `remove`, `agentscm hook`, `agentscm init-repo`, `agentscm update`, `agentscm uninstall`, and `agentscm hub login|token` all run on Windows. `agentscm client setup` and `quickstart` wire all 18 supported CLI/MCP harnesses (`CLIENTS` and `MCP_CLIENTS`, plus `--agent mcp`) and save checkout connections. The `client mcp` proxy and on-demand daemon (`agentscm client run --on-demand`) host the same-user `hook_relay` over Windows named pipes. Stable releases installed in `%USERPROFILE%\.agentscm\bin` verify Ed25519-signed updates automatically (every 24 hours, unless `AGENTSCM_NO_AUTO_UPDATE=1` or `agentscm client service auto-update off` is set) and on `agentscm update` (`status: "updated_locked"` if `agentscm.exe` is locked in use).

Unix-only today: managed LaunchAgent/systemd login startup services (`agentscm client service start|stop`) and automatic update-time integration refresh, the native Unix journal, shell `PATH` edits and `quickstart --json`, native local Hubs (Apple Silicon macOS only), and native workspace/ledger, `agentscm collisions`, `change-capture`, `continuity`, and `feedback` commands.

Windows builds are cross-checked and tested in CI, though few people have exercised them interactively yet. `agentscm uninstall` cannot delete the running `agentscm.exe` itself; it says so and leaves that file for you to delete.

## Downloaded in a browser

If you download a binary or installer (`.dmg`, `.pkg`, `.msi`) from the release page instead of using `install.sh` or `npx agentscm`, check its checksum (`SHA256SUMS` for `agentscm-<target>`, `INSTALLER_SHA256SUMS` for `AgentSCM-*` installers) and GitHub build-provenance attestation first (see [Verify by hand](#verify-by-hand)). Until live Apple Developer ID / notarization and Windows Authenticode signing credentials are provisioned in the release environment, release binaries and installers are unsigned (or ad-hoc signed on macOS), so the operating system warns about browser downloads:

- macOS: Gatekeeper blocks a quarantined, unsigned binary or installer. After checking the checksum and attestation, remove the quarantine mark (`xattr -d com.apple.quarantine <downloaded-file>`).
- Windows: SmartScreen may show "Windows protected your PC". Choose "More info", then "Run anyway", only after you have checked the checksum and attestation.

`install.sh` and `npx agentscm` verify the checksum, and the provenance when `gh` is installed and signed in, before running anything. A file written by `curl` or Node does not get the mark a browser adds (quarantine on macOS, mark-of-the-web on Windows), so a browser-less install normally does not hit these prompts. Antivirus software can still scan or block a new unsigned executable.

## Verify by hand

Download a release's files, check the checksum, and verify where the binary was built with
`gh attestation verify`. Replace `<version>` with the release version without its leading `v`.

On Linux and macOS:

```sh
export GH_HOST=github.com
cd "$(mktemp -d)"
base=https://github.com/agentscm/agentscm/releases/download/v<version>
curl -fsSLO "$base/SHA256SUMS" -O "$base/agentscm-<target>"
shasum -a 256 -c --ignore-missing SHA256SUMS   # on Linux: sha256sum -c --ignore-missing
gh attestation verify agentscm-<target> --repo agentscm/agentscm \
  --signer-workflow agentscm/agentscm/.github/workflows/release.yml \
  --source-ref refs/tags/v<version> --deny-self-hosted-runners
```

On Windows (PowerShell):

```powershell
$env:GH_HOST = "github.com"
$base = "https://github.com/agentscm/agentscm/releases/download/v<version>"
Invoke-WebRequest "$base/SHA256SUMS" -OutFile SHA256SUMS
Invoke-WebRequest "$base/agentscm-x86_64-pc-windows-msvc.exe" -OutFile agentscm-x86_64-pc-windows-msvc.exe
Get-FileHash -Algorithm SHA256 agentscm-x86_64-pc-windows-msvc.exe   # compare with its line in SHA256SUMS
gh attestation verify agentscm-x86_64-pc-windows-msvc.exe --repo agentscm/agentscm `
  --signer-workflow agentscm/agentscm/.github/workflows/release.yml `
  --source-ref refs/tags/v<version> --deny-self-hosted-runners
```

The signer-workflow, source-ref and deny-self-hosted-runners restrictions match the installers; the installers select GitHub.com for both authentication and verification. Without the signer and ref restrictions, an attestation from another workflow or branch could pass.

`<target>` is one of `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `x86_64-apple-darwin`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`. The Windows asset name ends in `.exe`.

### Releases published before the organization rename

Releases `0.1.0-alpha.1` through `0.1.0-alpha.8` were signed while the repository was
`counterbranch/agentscm`; every release from `0.1.0-alpha.9` on is signed by `agentscm/agentscm`.
The early attestations keep their original signer even though their download links now redirect,
so verify one of them against `counterbranch/agentscm` with its own tag, for example:

```sh
GH_HOST=github.com gh attestation verify agentscm-<target> --repo counterbranch/agentscm \
  --signer-workflow counterbranch/agentscm/.github/workflows/release.yml \
  --source-ref refs/tags/v0.1.0-alpha.8 --deny-self-hosted-runners
```

Do not guess the signer from a redirect or retry with the other one after a failure, and do not
skip the provenance check if the lookup fails.

## Publishing to npm (maintainers)

The `npm` job in `release.yml` runs after the GitHub release, in the `npm` environment. Configure required reviewers on that environment. It publishes with npm trusted publishing (OIDC): npm trusts this workflow and environment, so no token is stored. The job copies the attested build's `SHA256SUMS` (from the workflow artifact, not the release), `LICENSE`, `NOTICE`, and `THIRD_PARTY_NOTICES.md` into `packages/npm/` and publishes with `--provenance --access public --ignore-scripts` under the `latest` dist-tag for plain SemVer releases or `next` for suffixed prereleases (`*-*`).

A tag containing `-dry` skips the publish and succeeds; for any other tag the job fails if npm does not accept the publish, so a green release always has the package published. A dry-run tag must still equal `RELEASE.json`, `packages/npm/package.json`, and the pinned private source `Cargo.toml` `version` (for example `0.20.0-dry1` for tag `v0.20.0-dry1`). `RELEASE.json`, `LICENSE`, `NOTICE`, and `THIRD_PARTY_NOTICES.md` must all exist and be non-empty at the repository root, or `validate` stops the release before anything is built or published.
