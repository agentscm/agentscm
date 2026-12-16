# AgentSCM for VS Code & OpenVSX

Connects VS Code and OpenVSX-compatible editors to an AgentSCM Hub.

- Resolves `agentscm` (`agentscm.binaryPath`, `PATH`, or `~/.agentscm/bin/agentscm`) or silently installs the SHA-256-verified GitHub Release binary in the background.
- Supports 1-click Hub sign-in (loopback browser PKCE or `--device` fallback) and `<uriScheme>://agentscm.agentscm/connect?hub=<origin>` deep links.

Commands: `agentscm.connect` (Connect Workspace), `agentscm.signIn` (Sign In to Hub), `agentscm.showStatus` (Show Connection Status).

Settings: `agentscm.hubUrl`, `agentscm.binaryPath`, `agentscm.autoBootstrap` (`true`).

Source and license (`FSL-1.1-ALv2`): https://github.com/agentscm/agentscm
