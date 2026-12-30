---
title: "Manage connections on this computer"
---

# Manage connections on this computer

The installed native engine connects your coding agents to a Hub.
Use the existing setup command to connect to your team's Hub:

```sh
curl -fsSL https://agentscm.ai/install.sh | sh -s -- --hub-url https://hub.example.com
```

The Hub is the authority for shared Work, repository access and coordination. The self-hosted engine serves one read-only local page on a loopback Hub and no other web interface (the full web UI is part of [AgentSCM Hosted](https://agentscm.ai)); native source/workflow commands, local capture data
and an explicitly hosted Hub's API and database are unaffected by that.

## Sign in once per computer

`agentscm hub login` signs you and this computer in to the Hub. On a desktop it opens your
browser to authorize sign-in. The browser then opens the Hub's sign-in result page. The terminal
reports the signed-in account and computer or explains why sign-in failed. While waiting, the
terminal gives a progress update every 30 seconds and explains what to do if sign-in times out
after 3 minutes. Over SSH or without a display (or with `--device` or `AGENTSCM_NO_BROWSER=1`),
it shows a code to enter on another
device instead; when the Hub's GitHub App does not allow that, it says so and uses the browser
sign-in. Every failed step names what failed, for example that the sign-in link expired or that
the forge did not accept the code. What signing in gives you:

- **It lasts until revoked.** The Hub keeps a credential for this computer (only its digest, in
  the Hub's database), so a Hub restart or deploy does not sign you out, and there is no 8-hour or
  30-day limit. A computer unused for 90 days is signed out. The credential is kept in the
  owner-only `$XDG_CONFIG_HOME/agentscm/hub-sessions.json` (default under `~/.config`), next to
  the 8-hour session, and is sent only to the Hub that issued it. Signing in again on the same
  computer replaces its credential; the Hub never matches computers by name. Replacing it revokes
  the agent tokens the old credential issued. Sign-in renews each managed checkout for that Hub, including when the computer had already forgotten a revoked credential. AgentSCM names any checkout it could not renew. If you switch accounts, reconnect the affected checkouts explicitly.
- **Agents connect themselves** if you enable auto-connect for a Hub. The sign-in asks once at a terminal. Use `agentscm hub auto-connect on|off [--hub URL]` to change the setting or `agentscm client connect` to connect a single checkout. If auto-connect is enabled, hooks and the local MCP server look for a connection in a Git checkout even after the session starts. AgentSCM tries up to four eligible Hubs, starting with the default. It waits at most 2.5 seconds in a hook and reserves time to forward the hook event. If the connection finishes in the background, the next call picks it up. An unreachable Hub can be retried after 10 seconds. A Hub that says it lacks the repository is cached for five minutes, and may suggest the upstream if the repository is a fork. `agentscm client connect` asks the Hub regardless, and clears that marker when it succeeds. Signing in again lets the new credential bypass the old cooldowns. AgentSCM writes only to its config directory. A tool call that gives absolute paths in another connected checkout or sets `root` there goes to that checkout.
- **Working through a fork.** If nobody can connect the upstream repository, connect your fork to the Hub, make it this checkout's `origin`, keep the upstream as another remote and run `agentscm client connect` again. This changes where `git fetch origin` and `git push` go, and tools such as `gh` may treat `origin` differently, so it is your decision; AgentSCM never changes a remote. Coordination is per repository: people see each other only if they use the same connected fork, not one personal fork each. Pull requests opened on the upstream are not followed. When `client connect` or `client setup` finds `origin` not connected and the checkout has another remote on the same forge, the refusal names it. The client does not know whether that repository is your fork or is connected.
- **Tokens renew.** An agent token minted through this computer lasts 24 hours. When less than 12 hours remain, a hook can renew it in the background. If the token file goes missing, the token expires, or the Hub rejects its authentication, hooks and the local MCP server can renew it and try again using this computer's sign-in. The Hub rechecks access when it issues a replacement. A running session picks up the new token automatically. If the Hub takes too long, hooks allow the edit and a later call can pick up the replacement.
- **Agent labels carry no host name.** The token's label is `client-<id>-<hex>`, where `<id>` is a random machine id kept in a private
  `machine-id` file next to `hub-session.json` (never derived from the host name). To choose a name
  instead, write one line to `machine-name` in the same directory; labels then read `<name>-<hex>`
  (ASCII letters, digits, `-` and `_`, at most 50). Tokens already stored keep their old label until
  the token is replaced, and Work records that already copied it keep it. Hook and MCP text,
  Slack and pull-request text mask it; structured JSON fields such as `agent.name`
  and `lead_agent` and your own `agentscm hub token list` listing still
  show it.
- **Access is re-checked every time.** Each mint and renewal checks that you are still enabled
  and allowed on the Hub and still have the repository role (on a public repository Triage or
  more, on a private one read; on GitLab Reporter for private, Developer otherwise). The Hub asks
  the forge with the repository connection's own credential, never a stored token of yours. When
  something refuses, the agent's context and the CLI show the Hub's own sentence, such as
  `alice has Read on public repository acme/widgets; ask a repository owner for Triage or higher`,
  and the current token keeps working until it ends or is revoked. When the Hub or the forge does
  not answer, nothing is marked as needing attention; the next hook call tries again.

`agentscm hub whoami` shows, for each saved Hub, who this computer is signed in as, the
computer's name, whether auto-connect is on and the checkouts connected to it. Until you choose, `whoami` says what auto-connect does and
prints the command that chooses it (`agentscm hub auto-connect on|off --hub URL`). `agentscm client
doctor` checks a checkout's connection through this computer's credential, the way the next renewal
would, so it reports a verified connection even when no agent is running. It also prints one line
for each session that has reported to the Hub, latest first, and `--json` prints the Hub's reply
instead. `client setup` and `client check` print when the agent token ends and, for a token minted
through this computer, that it renews automatically; `agentscm client renew` renews it by hand if
renewal fails. A token file given to `client setup` is never renewed.

Your computers: `agentscm hub devices list` shows each one with its name, last use and the
repositories connected through it, live ones first; `agentscm hub devices rename NAME` renames
this one; `agentscm hub devices revoke dev_…` signs one out (from any of your computers). Revoking a computer revokes every
agent token minted through it, so its agents stop at their next call, and ends the session that
signed it in. `agentscm hub logout` signs this computer out the same way and warns if the Hub could
not be told. Hub administrators can revoke any computer. See
computer credentials.

Sign-ins made before computers had credentials keep working until their session ends; while that
session lives, the next connect, renewal enrolls this computer without
asking. Existing 30-day tokens keep working and are renewed into 24-hour ones once the computer
has a credential. A sign-in that has already expired needs one more sign-in.

## Local controls

```sh
agentscm client status --check
agentscm client doctor
agentscm client service status
agentscm client service stop
agentscm client service start
agentscm hub whoami
agentscm hub auto-connect off --hub https://hub.example.com
agentscm hub devices list
agentscm hub logout --hub https://hub.example.com
```

`client status` distinguishes configured connections from observed native integration coverage.
`client doctor` reports the Hub binding and native onboarding evidence; missing hooks or trust are
not a successful connection test.

On macOS, the verified installer/setup flow configures a per-user launchd resident from the same
versioned native executable. It retries retained reports, observes only qualified native host exits
and refreshes declared dependencies. It runs no model, starts no coding agent, sends no native
wake and serves no HTTP listener. Existing native hook waiters still deliver notices; a closed
agent session remains a resume/recovery action.

`client service stop` keeps the resident stopped across login and later setup/updates; `start` is
the explicit way to enable it again. `client service status` reports the invoked, installed and
running versions separately, lists running `client mcp` proxies older than the installed binary
(`stale_mcp_proxies`, or `null` when unavailable), and reports `auto_update` status while retaining
unknown recovery state. For stable releases installed in `~/.agentscm/bin` (`%USERPROFILE%\.agentscm\bin`
on Windows), AgentSCM checks for a newer plain stable release—every 6 hours while the macOS resident
runs, or every 24 hours via a detached background check from CLI/`client mcp` activity on Linux,
Windows, and macOS hosts without a running resident—verifies `SHA256SUMS.sig` with Ed25519 against
the compiled-in release public key plus the binary SHA-256 checksum, installs into `~/.agentscm/bin/`,
and prunes older auto-managed binaries beyond the current and previous versions. On macOS, a running
resident also triggers a detached one-shot launchd handoff (`start --handoff`) that respects an
explicit `stop` and records the handoff outcome (`handoff_complete` or `handoff_rolled_back` in
`auto_update.last_result`). A managed resident also restarts this way within a minute of any other
build being installed, development builds included, unless that build is an older release; each
installed version is tried once, and not at all while automatic updates are off. When no public release is available to this computer, the check
records `no_public_release` and no error. Run `agentscm update` to check and install immediately.
Auto-update skips executables outside `~/.agentscm/bin` and never moves `~/.agentscm/bin/agentscm` backwards or off a
newer/dev binary (`link_ahead`), and pruning never removes manual/dev binaries or any executable
pinned by `client_service`, `~/.agentscm/bin/agentscm`, `quickstart.json`, or a live `client mcp`
proxy process. On macOS and Linux, automatic updates and `agentscm update` non-interactively refresh
installed user-scope agent integrations once per version (`auto_update.refreshed_version`) and record
any step still needing a person—such as running `/hooks` in Codex when plugin `hooks.json` changes,
or resolving a CLI setup failure—in `auto_update.manual_attention`, which surfaces in
`client service status` and `agentscm_setup_status`. Disable automatic updates for one environment
with `AGENTSCM_NO_AUTO_UPDATE=1`, or persist the preference with
`agentscm client service auto-update off|on`. `client mcp` started from `~/.agentscm/bin` is a thin
shim: it runs the installed binary as its server (one per agent session) and, once an update
replaces that binary, waits until no call is in flight, starts the new one and replays the
session's `initialize`, so open agents move to the new version without a restart or a dropped call.
A call the server was running when it crashed gets an error saying it may not have finished.
Development builds outside `~/.agentscm/bin` serve in-process. `SessionStart` and `client mcp` note
stale MCP proxies (proxies from before the shim, which never reload) until affected agents are
reopened. `client status` also reports pending/stalled
journal coverage. Installing a package version changes the installed binary; only the next
setup/quickstart run, `agentscm update`, or automatic resident release update on macOS hands the
resident over to that version.

An observed exit or session end ends the Hub session and leaves the Work it leads, and that Work's
holds, as they are (session end). An observed exit that the Hub cannot
qualify is parked locally without ending the Hub session. Pending reports remain eligible for
recovery; a session's file intents still end on the Hub as Who holds a file describes.
Status separates pending and retained journal records and reports `journal_full` when the
512-record limit is reached. Uncertain attempts are kept; new journal admissions and Codex queue
dispatch stop at that limit. Claude and Copilot can still deliver hook context, but a full journal
cannot retain its transport report. Restore connection or file access where possible; seek support
for a full unresolved journal instead of deleting evidence that prevents duplicate execution.

On macOS, Linux and Windows, a hook from the installed `~/.agentscm/bin` executable that finds no
local relay starts a detached on-demand daemon (`client run --on-demand`) and sends that hook
directly. Later hooks reuse the daemon's pooled Hub connection over a same-user Unix socket or named
pipe. The daemon exits after 10 minutes without hooks. When `client service` is not configured
and it owns the relay, it also takes the resident's journal and maintenance (never on Windows), and then it waits for
deliverable reports before exiting. When the binary, version or Hub binding changes, it finishes the calls it has accepted
and exits, and the next hook starts the new one. If no daemon answers, hooks go directly to the Hub.
`client service status` lists recent daemons (`daemons`: version, pid, uptime, connected sessions)
and `pending_journal_items`, and `client doctor` prints the same. Development builds outside
`~/.agentscm/bin` never start a daemon. While a daemon holds the journal, a foreground `client run`
reports that another resident owns it; stop the daemon (SIGTERM) or let it go idle first.

A source/manual quickstart does not newly enable managed startup. Use `client service start`
explicitly on macOS, or `client run` in a Unix foreground session. Linux managed startup is not
implemented; Windows retains next-call delivery. Without a running resident, ordinary hooks/MCP
and hold expiry on the Hub remain available, with no background dependency-refresh guarantee.

On macOS and Linux, from 0.22.1: to stop sharing your own conversation bodies for a repository on
every computer, run `agentscm change-capture opt-out` in the checkout; `opt-in` resumes only while the repository shares them. `set-mode --root <checkout> --mode metadata-only`
changes one local capture binding. `unconfigure` disables that checkout's capture and retains its
spool. Turning sharing off stops future uploads; existing Hub copies need explicit deletion or
expiry. See capture controls and recovery.

`agentscm client remove` removes a checkout's AgentSCM wiring and revokes its owned agent token.
`agentscm uninstall` removes what setup recorded; Hub and capture data are retained by default.
A resident is stopped before connections, credentials or program files are retired. Its explicit
stopped preference and pending journal evidence remain in private config. A changed executable,
service file or unknown receipt blocks cleanup and retains the files needed for inspection.
A failed remote revocation leaves the state needed to retry and reports that the credential may
remain valid. Do not delete that recovery state to hide an incomplete uninstall.

## Earlier local dashboards

`agentscm open` no longer starts a detached presentation service. If an earlier installation left
one running, `agentscm open --stop` confirms its instance before stopping it. A mismatched or
unreachable instance is left unchanged with a recovery diagnostic. Existing private files under
`front-door/` are not automatically deleted. This cleanup does not stop an optional self-hosted Hub.

## Limits

- Auto-connect sends the checkout's forge host and `owner/name` to each opted-in Hub (up to four),
  including Hubs that do not have that repository.
- A stolen computer credential can mint repository agent tokens until revoked or expired from
  inactivity. Keep the config directory private and revoke a lost computer.
- Losing repository access is checked at token renewal; revoking the computer or disabling the
  account revokes its agent tokens immediately.
- The self-hosted engine serves one read-only local page on a loopback Hub and no other web interface (the full web UI is part of [AgentSCM Hosted](https://agentscm.ai)); setup, controls and diagnostics use the CLI, MCP and HTTP APIs.
