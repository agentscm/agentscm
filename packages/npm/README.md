# agentscm

**Stop paying for the same code twice.** AgentSCM catches rework and merge conflicts across parallel coding agents
(Claude Code, Codex, Cursor, GitHub Copilot, Gemini CLI and MCP clients): each agent sees who else is editing a
file before it edits, and branches and worktrees are checked for conflicts before merge, alongside your existing
Git and GitHub or GitLab. It never locks a file and its hooks fail open. The project's mission is to cut about 30%
off the coding-agent SDLC bill (a target, not yet a measured result).

```sh
npx agentscm demo                    # three scripted agents against a real local Hub, no setup
npx agentscm collisions --worktrees  # read-only conflict check of this repository's worktrees
npx agentscm                         # set up this computer for every coding agent it finds
```

Documentation: https://docs.agentscm.dev · Website: https://agentscm.ai

## What this package does

```
npx agentscm downloads the release binary from GitHub Releases and checks its SHA-256 checksum before it runs; no install scripts. Usage reporting is off until you run `agentscm telemetry on`.
```

## Usage

```sh
npx agentscm              # starts the setup guide (`agentscm quickstart`)
npx agentscm --yes        # passes flags to `agentscm quickstart`
npx agentscm --version    # prints the version (`--help` also passes through)
npx agentscm uninstall    # runs any other subcommand as given
```

The binary is kept in `~/.agentscm/bin` (`%USERPROFILE%\.agentscm\bin` on Windows). The checksum is always verified; provenance is verified when the GitHub CLI (`gh`) is installed and signed in, and otherwise the script says it was not checked. The notice above and that one-line result are printed when a version is first downloaded (not before `--help`); later runs start AgentSCM directly, and `AGENTSCM_INSTALL_VERBOSE=1` prints them on every run. Supported: Linux and macOS on x64 and arm64, and Windows on x64 (a subset of commands). Elsewhere, use Docker.

Details, manual verification and Docker: [docs/install.md](https://github.com/agentscm/agentscm/blob/main/docs/install.md). Source and license (FSL-1.1-ALv2): https://github.com/agentscm/agentscm
