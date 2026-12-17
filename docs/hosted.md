---
title: "Self-hosted team Hub setup (agent-guided)"
---

# Self-hosted team Hub setup (agent-guided)

> **Self-hosted Community Edition (public beta, `0.x`).** You operate the Hub on your own infrastructure, and Hub database migrations run automatically on startup (back up before upgrading; the database cannot be downgraded). CLI flags and HTTP APIs may evolve between `0.x` releases. For a managed Hub with a web UI, see [AgentSCM Hosted](https://agentscm.ai/hosted/) (private, closed beta). See the [changelog](../CHANGELOG.md) for release notes.

This guide is for a coding agent working through a self-hosted team Hub setup with a person. A self-hosted team Hub is one shared `agentscm hub serve` process on a server, which a team's agents connect to over HTTPS.

**First, confirm with the person that they really want to operate their own team Hub.** If their team's hub already runs, they do not need this guide: have them run `curl -fsSL https://agentscm.ai/install.sh | sh -s -- --hub-url URL` in their terminal, which signs them in through the browser. If they only want live collision warnings for their own machine, stop and have them run the following and choose "Run it on this machine":

```sh
curl -fsSL https://agentscm.ai/install.sh | sh
```

## How to work

- Go one step at a time. After each step run its check and show the person the result.
- If a check fails, stop and ask the person. Do not improvise server, firewall, DNS or proxy changes, and do not skip a failed check.
- Never paste secrets into chat, issues, logs or commit messages. This covers OAuth client secrets, agent tokens, database and S3 passwords, and the one-time setup link. Pass secrets as `*_FILE` variables or from the person's own shell.
- Do not describe anything in the [roadmap](roadmap.md) marked Proposed as working.

## 1. Prerequisites

Ask the person for each of these. Do not create accounts for them.

- A server they control, with either Docker and Docker Compose, or the `agentscm` binary.
- A DNS name (this guide uses `hub.example.com`) and a reverse proxy that terminates TLS. The hub does not terminate TLS. Plain `http` is accepted only for loopback addresses.
- A GitHub or GitLab account that can administer the repository, to create the sign-in app. Sign-in uses the forge's OAuth app; `AGENTSCM_GITHUB_*` or `AGENTSCM_GITLAB_*` variables enable it ([sign-in configuration](hub.md#sign-in-configuration-environment-only)).
- PostgreSQL and an S3-compatible store only if they want the `postgres` profile. The default is SQLite and local object files, which is the simpler choice. PostgreSQL has no TLS in this build.

## 2. Run the hub

### Compose (recommended)

On the server, from a checkout of this repository, with the public URL set to the HTTPS address the team will use:

```sh
export AGENTSCM_PUBLIC_URL=https://hub.example.com
docker compose -f compose.hub.yaml --profile default up -d --build
```

Run exactly one profile at a time. The other profile is `postgres` (PostgreSQL and an S3-compatible store); set your own `AGENTSCM_PG_PASSWORD` (URL-safe), `AGENTSCM_S3_ACCESS_KEY_ID` and `AGENTSCM_S3_SECRET_ACCESS_KEY` before using it, because the defaults in `compose.hub.yaml` are local-trial values. See [Running in containers](hub.md#running-in-containers).

The compose file publishes `127.0.0.1:7332` only. The proxy in step 3 forwards to it. Optional `AGENTSCM_POLL_SECONDS` (default 300) sets the forge polling interval.

### Binary

```sh
export AGENTSCM_DATABASE_URL=sqlite:///srv/agentscm/hub/hub.sqlite
agentscm hub serve --bind 127.0.0.1:7332 --public-url https://hub.example.com \
  --objects /srv/agentscm/hub/objects --secrets /srv/agentscm/hub/secrets
```

The database directory must exist. The secrets directory is created mode 0700, and the hub refuses to start if group or others can reach it. Other flags: `--poll-seconds`, `--activity-days`, `--shared-conversation-retention-days`, `--public` (needed only for a non-loopback `--bind`). Run it under a supervisor with a single instance; see [Deployment](deployment.md).

Check: `docker compose -f compose.hub.yaml --profile default ps` shows `hub` running, or the binary stays up with no startup error.

## 3. TLS and public URL

Put a reverse proxy (Caddy, nginx, Tailscale Funnel or similar) in front of `127.0.0.1:7332` and terminate TLS there. `--public-url` (compose: `AGENTSCM_PUBLIC_URL`) must be exactly the HTTPS origin browsers and the forge use. The OAuth redirect URI is `https://hub.example.com/v1/hub/login/<provider>/callback`, where `<provider>` is `github` or `gitlab`. Keep the setup link out of proxy access logs and do not log `Authorization` headers. The proxy should also enforce deadlines, size limits and rate limits ([HTTPS and proxy boundary](deployment.md#https-and-proxy-boundary)).

Check, from any machine:

```sh
curl -fsS https://hub.example.com/v1/hub/health
```

It returns `{"status":"ok","storage":"sqlite",...}` (or `postgres`). This proves only that the process and database answer. It does not prove sign-in, a forge connection or an agent connection.

## 4. Sign-in and administrators

Sign-in needs a forge app, and creating the GitHub App needs a signed-in administrator, so a fresh hub writes a one-time setup link (valid 10 minutes, single use; a restart makes a new one). Follow [First run](hub.md#first-run):

1. Read the link on the server: `docker compose -f compose.hub.yaml exec hub cat /data/secrets/bootstrap-setup-url` (service `hub-postgres` for the `postgres` profile). Give it to the person to open in a browser signed in to GitHub. Do not echo it into chat.
2. The person creates the app and installs it on one repository. The hub then prints `AGENTSCM_GITHUB_CLIENT_ID=...` and `AGENTSCM_GITHUB_CLIENT_SECRET_FILE=...`.
3. Set those two variables plus `AGENTSCM_ADMINS=github:YOUR_LOGIN` (prefer the numeric form `github:#ID`), then restart the hub. Sign-in is not reloaded without a restart. Optionally set `AGENTSCM_ALLOWED_USERS` to restrict who can sign in.
4. For GitLab, or a self-managed forge, use the `AGENTSCM_GITLAB_*` or `AGENTSCM_GITHUB_URL` variables in [sign-in configuration](hub.md#sign-in-configuration-environment-only).

Check, from the person's machine:

```sh
agentscm hub login --hub https://hub.example.com --provider github
agentscm hub connections list
agentscm hub connections refresh <id>
```

`list` shows the connection and `refresh` discovers and polls its repositories.

### Who may use the hub, decided by an embedding program

A program that runs the hub as a library can replace the allow list and the forge's role check with its own rules: `HubState::with_access` takes an `agentscm::hub::access::Access`, which answers, for one person, which connected repositories they may use and at which level (`Read`, `Contribute` or `Administer`), or that they may not use the hub at all. The library API is internal and unstable; this is not a configuration setting.

- The hub asks on every request: at sign-in, for every browser-session request, and for every agent token, the agent hooks included. A change takes effect on the next request, with no cache, new sign-in or restart. A token keeps the repository it was minted for by its forge id, so a rename does not end it.
- Someone it refuses cannot sign in (403 `not_allowed`), even with a forge role. Their open web sign-in gets 403 `not_allowed` and their tokens 403 `insufficient_role` on their next request, as does a request for a repository it does not grant. Administrators in `AGENTSCM_ADMINS` may still sign in, and reach a repository's data only through a grant, but can still switch any connected repository's conversation sharing, skill status and digest. List them by `#id`.
- Someone with `Read` sees what readers see. A change through a web sign-in gets 403 `read_only`. Their agent tokens act as read-only, including ones minted before. Rows of `GET /v1/hub/session/repositories` carry `read_only`, so a client can hide what that person cannot do.
- The program can sign a person in on the browser after checking who they are itself, with `agentscm::hub::login::sign_in_browser`. That person is a forge account, so their tasks, sessions and conversations are the ones their agents report.
- `agentscm::hub::http::serve_with` runs the hub as `hub serve` does, and lets the program change its state and add routes, which get the hub's own body and time bounds (`agentscm::hub::router_with`).
- `HubState::with_work_history` sets how many seconds of stand-up history each repository keeps, at least a day; `GET /v1/hub/repos/{repo}/retention` reports it as `work.compaction.after_seconds`. Without it every repository keeps a week.
- `HubState::with_shared_conversation_retention` sets how many days each repository keeps an uploaded shared conversation, 0 to 3650; 0 keeps none, so the hub asks that repository's clients for no uploads and refuses them (403 `sharing_off`). `GET /v1/hub/whoami` and `GET /v1/hub/repos/{repo}/retention` (`shared_conversations.retention_days`) report it. A body keeps the expiry set at its upload. Without it every repository keeps `--shared-conversation-retention-days`.

## 5. Connect the team's clients

Each developer, from a clone of the connected repository:

```sh
curl -fsSL https://agentscm.ai/install.sh | sh -s -- --hub-url https://hub.example.com
```

This signs that machine in to the hub and sets up every detected coding agent on supported Unix hosts (the same setup as `agentscm client setup`). To choose agents, pass `--only` once for each, such as `--only claude --only codex`. See [team member onboarding](team-member-onboarding.md).

The host owns every project, plugin, hook and MCP trust prompt. The person must approve those themselves; do not edit trust records. Each repository needs its own agent token, and a token's repository must be connected on the hub.

## 6. Check that it worked

```sh
agentscm client list
agentscm client check
```

`list` is local and prints no tokens. `check` verifies the saved connection against the hub. Then:

- Start a real agent task and confirm its session appears for that repository.

A passing `check` proves only the local binding. See [Verify trust and behavior](team-member-onboarding.md#verify-trust-and-behavior) for per-agent proof, and do not fabricate hook or MCP traffic to qualify an agent.

## 7. Known breakages and limits

- Revoked or expired tokens do not release their intents. (Browser sign-ins and computer credentials are stored in the Hub's database, so a restart does not sign anyone out.)
- Nothing is locked. Intents and collision warnings are advice. Only edit and write tool calls are announced before they run. Shell writes are not announced; Claude Code and Codex hooks can report afterwards which files a shell call changed (see [shell-call observation](agents.md#shell-call-observation)).
- GitHub and GitLab sync and GitHub publishing have been tested only against in-process fakes, not live forges. `agentscm hub publish` cannot create GitLab merge requests; attached-worktree candidate merge requests are tested only against a fake GitLab.
- Hub database migrations run automatically on startup, and downgrades are not supported. Back up before upgrading, and keep the hub and clients on compatible `agentscm` versions. SQLite backup is cold: stop the hub first ([backup](hub.md#running-in-containers)).
- One writable hub process per data directory. There is no high availability, failover or online backup, and nothing is measured at tens or hundreds of agents.
- The stock `Dockerfile` default command runs the unauthenticated read-only `agentscm serve`. Use `compose.hub.yaml` (which runs `hub serve`) and never expose `serve` on a network.
- Windows supports only a subset of commands. The five agent integrations are candidate behavior and are not fully qualified against a hosted hub.
- Not implemented, so do not rely on them: optional native authority and cutover from Git, and measured scale ([roadmap](roadmap.md)).

Full list: [changelog](../CHANGELOG.md), [hub limits](hub.md#limits), [deployment](deployment.md).

## 8. Reporting problems

Open an issue at <https://github.com/agentscm/agentscm/issues> with the version, the step that failed and the exact error. Remove tokens, URLs with setup links, and private repository names first. Report suspected vulnerabilities privately, not in an issue; see [SECURITY.md](../SECURITY.md).
