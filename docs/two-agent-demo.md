---
title: "Two-container Hub walkthrough"
---

# Two-container Hub walkthrough

> **Alpha: not for production.** APIs, CLI, storage and schemas may change without migration. See the [README](../README.md) for status and the [changelog](../CHANGELOG.md) for known limits.

This walkthrough starts a coordination [Hub](hub.md) with Docker, connects it to a GitHub repository, and demonstrates a contested-edit warning with scripted hook calls from two containers. It takes about fifteen minutes and needs Docker, a web browser signed in to GitHub, and a repository where you can install a GitHub App. It does not launch live Claude Code or Codex sessions. Everything runs on one host over loopback, which is why plain `http://` is fine here; agents on other machines need the Hub behind an `https://` proxy (see [hub](hub.md)).

## 1. Start the hub

```sh
docker compose -f compose.hub.yaml --profile default up -d   # builds the image; serves http://127.0.0.1:7332
```

A new hub has no GitHub App yet, so it writes a one-time setup link. Read it (it is valid for ten minutes):

```sh
docker compose -f compose.hub.yaml exec hub cat /data/secrets/bootstrap-setup-url
```

## 2. Create the GitHub App and install it

Open the link in the browser, create the app, then follow the install link on the success page and choose the repository. The success page prints `AGENTSCM_GITHUB_CLIENT_ID=...` and `AGENTSCM_GITHUB_CLIENT_SECRET_FILE=...`. Set both, name yourself an administrator, and restart the hub; sign-in is not reloaded without a restart:

```sh
export AGENTSCM_GITHUB_CLIENT_ID=...  AGENTSCM_GITHUB_CLIENT_SECRET_FILE=...  AGENTSCM_ADMINS=github:YOUR_LOGIN
docker compose -f compose.hub.yaml --profile default up -d
hub=$(docker compose -f compose.hub.yaml --profile default ps -q hub)
```

In the GitHub App's settings, enable **Device Flow**: the sign-in below prints a code and a URL, because a container's loopback port is not reachable from the browser.

## 3. Sign in, connect the repository, mint two tokens

These helper containers share the hub's network namespace, so they reach it over loopback; the session and tokens are kept in the `agentscm-client` volume.

```sh
c() { docker run --rm --network container:$hub -v agentscm-client:/data -e HOME=/data "$@"; }
c agentscm:local hub login --hub http://127.0.0.1:7332 --provider github
c agentscm:local hub connections list                 # shows the app as con_...
c agentscm:local hub connections refresh con_...      # connects the repository now instead of at the next poll
for n in a b; do
  c --entrypoint sh agentscm:local -c "umask 077; agentscm hub token create --name claude-$n --repo OWNER/NAME > /data/$n.token"
done
```

Token creation needs the repository to be connected and readable by you. If it fails with "your forge account can't see that repository", check that the app is installed on `OWNER/NAME` and that `connections refresh` has run.

## 4. Two agents, one file

Each agent runs in its own container. The checkout is a scratch repository whose remote names `OWNER/NAME`. Each agent's Claude Code hook is fed recorded hook JSON for an edit to the same file.

```sh
agent() { # TOKEN
  docker run --rm -i --network container:$hub -v agentscm-client:/data:ro -e HOME=/tmp \
    -e AGENTSCM_HUB_TOKEN_FILE=/data/$1.token \
    --entrypoint sh agentscm:local -c "git init -q /tmp/r && git -C /tmp/r remote add origin git@github.com:OWNER/NAME.git && cd /tmp/r && agentscm hook claude --hub-url http://127.0.0.1:7332 --repo OWNER/NAME"
}
edit() { # SESSION
  echo "{\"session_id\":\"$1\",\"cwd\":\"/tmp/r\",\"hook_event_name\":\"PreToolUse\",\"tool_name\":\"Edit\",\"tool_input\":{\"file_path\":\"/tmp/r/src/billing.rs\"}}"
}
# Agent A edits the file. No warning means no one else holds it; A's session now does.
edit a1 | agent a
# Agent B is about to edit the same file.
edit b1 | agent b
```

B's first edit is refused once, with a reason naming A's session. The Hub also asks A's session to hand the file over. If B repeats the edit, it goes through, and nothing is locked (see [warn once](hub.md#warn-once)). Only work the Hub has been told about is visible.

## 5. Use it for real

On each machine, run `agentscm client setup --agent <agent> --hub <hub>` in the checkout (or `agentscm quickstart`, which runs it for you): it signs in, mints a private token and adds that agent's hooks and MCP server, as described in [supported agents](agents.md). To go beyond one host, put the hub behind TLS and follow the [hub guide](hub.md).
