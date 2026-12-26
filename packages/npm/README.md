# agentscm

```
npx agentscm downloads the release binary from GitHub Releases and checks its SHA-256 checksum before it runs; no install scripts. Usage reporting is off until you run `agentscm telemetry on`.
```

## Usage

```sh
npx agentscm              # starts the setup guide (`agentscm quickstart`), connecting to https://app.agentscm.ai by default
npx agentscm login        # signs in to https://app.agentscm.ai (or `--hub-url URL`)
npx agentscm --yes        # passes flags to `agentscm quickstart`
npx agentscm --version    # prints the version (`--help` also passes through)
npx agentscm uninstall    # runs any other subcommand as given
```

The binary is kept in `~/.agentscm/bin` (`%USERPROFILE%\.agentscm\bin` on Windows). The checksum is always verified; provenance is verified when the GitHub CLI (`gh`) is installed and signed in, and otherwise the script says it was not checked. The notice above and that one-line result are printed when a version is first downloaded (not before `--help`); later runs start AgentSCM directly, and `AGENTSCM_INSTALL_VERBOSE=1` prints them on every run. Prebuilt release binaries are published for Linux (x86_64, arm64), macOS (arm64, x86_64) and Windows (x86_64 via `npx agentscm`).

Details and manual verification: [docs/install.md](https://github.com/agentscm/agentscm/blob/main/docs/install.md). Releases and license (FSL-1.1-ALv2): https://github.com/agentscm/agentscm
