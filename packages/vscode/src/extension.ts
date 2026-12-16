import * as vscode from 'vscode';
import { collectKnownHubs, connectWorkspace, isRemoteHeadless, SignInPrompt, signIn } from './auth';
import { bootstrapBinary, BootstrapOutcome } from './bootstrap';
import { discoverGitRoot, readStatus } from './cli';
import { detectIdeHost, isCheckoutConnected, maybeAutoSetupHost, registerMcpProvider, SetupAgent, setupHostMcp } from './mcpProvider';
import { createUriHandler, validateHubOrigin } from './uriHandler';

export function activate(context: vscode.ExtensionContext): void {
  const output = vscode.window.createOutputChannel('AgentSCM');
  let bootstrapTask: Promise<BootstrapOutcome> | undefined;
  const autoConfigured = new Set<string>();
  const config = () => {
    const cfg = vscode.workspace.getConfiguration('agentscm');
    return { hubUrl: cfg.get<string>('hubUrl', '').trim(), binaryPath: cfg.get<string>('binaryPath', '').trim(), autoBootstrap: cfg.get<boolean>('autoBootstrap', true), forceProvider: cfg.get<boolean>('mcp.forceProvider', false) };
  };
  const hasExtension = (id: string) => Boolean(vscode.extensions?.getExtension?.(id));
  const detectedHost = detectIdeHost({ appName: vscode.env.appName, uriScheme: vscode.env.uriScheme, hasExtension });
  let mcp: ReturnType<typeof registerMcpProvider>;
  const autoSetup = (binaryPath: string, dir?: string) => { if (dir) void maybeAutoSetupHost({ supported: mcp.supported, host: detectedHost, binaryPath, workspaceDir: dir, seen: autoConfigured, log: (m) => output.appendLine(m) }); };
  const ensureCli = (): Promise<BootstrapOutcome> => (bootstrapTask ??= bootstrapBinary({ configuredPath: config().binaryPath, autoBootstrap: config().autoBootstrap }).then((res) => {
    output.appendLine(res.mode === 'binary' ? `AgentSCM CLI ready (${res.source}): ${res.binaryPath}` : `AgentSCM CLI unavailable: ${res.reason}`);
    if (res.mode === 'binary') autoSetup(res.binaryPath, workspaceDir());
    void mcp?.refresh();
    return res;
  }));
  const showCliUnavailable = async (reason: string) => {
    const picked = await vscode.window.showWarningMessage(
      `agentscm CLI unavailable: ${reason}. Configure agentscm.binaryPath or retry.`,
      'Open Settings',
      'Retry',
    );
    if (picked === 'Open Settings') await vscode.commands.executeCommand('workbench.action.openSettings', 'agentscm.binaryPath');
    else if (picked === 'Retry') { bootstrapTask = undefined; await ensureCli(); }
  };
  const workspaceDir = (): string | undefined => {
    const active = vscode.window.activeTextEditor?.document.uri;
    const folder = (active ? vscode.workspace.getWorkspaceFolder(active) : undefined) ?? vscode.workspace.workspaceFolders?.[0];
    return folder?.uri.scheme === 'file' ? folder.uri.fsPath : undefined;
  };
  mcp = registerMcpProvider({
    getBootstrap: ensureCli, getConfig: () => ({ hubUrl: config().hubUrl, forceProvider: config().forceProvider }),
    getWorkspaceDirs: () => (vscode.workspace.workspaceFolders ?? []).filter((f) => f.uri.scheme === 'file').map((f) => f.uri.fsPath),
    appName: vscode.env.appName, uriScheme: vscode.env.uriScheme, lm: vscode.lm, createEmitter: () => new vscode.EventEmitter<void>(),
    hasExtension: typeof vscode.extensions?.getExtension === 'function' ? hasExtension : undefined,
    createStdio: (l, c, a, e, cwd) => { const d = new vscode.McpStdioServerDefinition(l, c, a, e); d.cwd = vscode.Uri.file(cwd); return d; },
    createHttp: (l, u, h) => new vscode.McpHttpServerDefinition(l, vscode.Uri.parse(u), h),
  });
  const promptForHub = async (value: string) => vscode.window.showInputBox({
    title: 'AgentSCM Hub URL', prompt: 'Enter the AgentSCM Hub origin (https://... or http://127.0.0.1:<port>)', value,
    validateInput: (val) => { const r = validateHubOrigin(val.trim()); return r.ok ? undefined : r.reason; },
  });
  const showPrompt = async (p: SignInPrompt) => {
    let host = p.url;
    try { host = new URL(p.url).host; } catch {}
    const msg = p.code ? `Sign in at ${host} with code ${p.code}` : `Complete AgentSCM sign-in at ${host} in your browser`;
    if ((await vscode.window.showInformationMessage(msg, `Open ${host}`)) === `Open ${host}`) await vscode.env.openExternal(vscode.Uri.parse(p.url));
  };
  const runConnect = async (hubOrigin?: string, auto = true) => {
    const out = await ensureCli();
    if (out.mode !== 'binary') { await showCliUnavailable(out.reason); return; }
    const dir = workspaceDir();
    if (!dir) { vscode.window.showWarningMessage('Open a local workspace folder to connect AgentSCM.'); return; }
    const res = await connectWorkspace(out.binaryPath, dir, {
      hubOrigin: hubOrigin ?? (config().hubUrl || undefined),
      useDevice: isRemoteHeadless(process.env, vscode.env.remoteName),
      onPrompt: (p) => void showPrompt(p),
      confirmReplace: async (h) => (await vscode.window.showWarningMessage(`Replace existing connection with ${h}?`, { modal: true }, 'Replace')) === 'Replace',
      resolveHubOrigin: () => promptForHub(config().hubUrl),
    });
    if (res.status === 'connected') { vscode.window.showInformationMessage(`AgentSCM connected${res.repository ? ` (${res.repository})` : ''}.`); if (auto) autoSetup(out.binaryPath, dir); void mcp.refresh(); }
  };
  context.subscriptions.push(
    output, mcp,
    vscode.workspace.onDidChangeConfiguration((e) => {
      if (e.affectsConfiguration('agentscm.binaryPath') || e.affectsConfiguration('agentscm.autoBootstrap')) { bootstrapTask = undefined; void ensureCli(); }
      else if (e.affectsConfiguration('agentscm.hubUrl') || e.affectsConfiguration('agentscm.mcp.forceProvider')) void mcp.refresh();
    }),
    vscode.workspace.onDidChangeWorkspaceFolders(() => { void mcp.refresh(); void ensureCli().then((r) => { if (r.mode === 'binary') autoSetup(r.binaryPath, workspaceDir()); }); }),
    ...(vscode.extensions?.onDidChange ? [vscode.extensions.onDidChange(() => { void mcp.refresh(); })] : []),
    vscode.window.registerUriHandler(createUriHandler({
      getKnownHubs: async () => { const out = await ensureCli(); return collectKnownHubs(out.mode === 'binary' ? out.binaryPath : undefined, config().hubUrl); },
      confirmUnknownHub: async (h) => (await vscode.window.showWarningMessage(`Connect workspace to Hub ${h}?`, { modal: true }, 'Connect')) === 'Connect',
      connectToHub: (h) => runConnect(h),
      showError: (m) => void vscode.window.showErrorMessage(m),
    })),
    vscode.commands.registerCommand('agentscm.connect', () =>
      runConnect().catch((e) => void vscode.window.showErrorMessage(`AgentSCM Connect failed: ${e instanceof Error ? e.message : String(e)}`)),
    ),
    vscode.commands.registerCommand('agentscm.signIn', async () => {
      try {
        const out = await ensureCli();
        if (out.mode !== 'binary') { await showCliUnavailable(out.reason); return; }
        const hub = config().hubUrl || (await promptForHub(''));
        if (!hub) return;
        await signIn(out.binaryPath, hub, { useDevice: isRemoteHeadless(process.env, vscode.env.remoteName), onPrompt: (p) => void showPrompt(p) });
        vscode.window.showInformationMessage(`Signed in to ${hub}.`);
        void mcp.refresh();
      } catch (e) { vscode.window.showErrorMessage(`AgentSCM Sign In failed: ${e instanceof Error ? e.message : String(e)}`); }
    }),
    vscode.commands.registerCommand('agentscm.setupHostMcp', async () => {
      try {
        const out = await ensureCli(); if (out.mode !== 'binary') { await showCliUnavailable(out.reason); return; }
        const dir = workspaceDir(); if (!dir) { vscode.window.showWarningMessage('Open a local workspace folder to configure host MCP.'); return; }
        const host = detectedHost ?? (await vscode.window.showQuickPick(['cursor', 'windsurf', 'antigravity', 'cline', 'roo', 'copilot', 'mcp'], { title: 'Select AgentSCM Host Agent' })) as SetupAgent | undefined;
        if (!host) return;
        if (!(await isCheckoutConnected(out.binaryPath, dir))) { await runConnect(undefined, false); if (!(await isCheckoutConnected(out.binaryPath, dir))) return; }
        const res = await setupHostMcp(out.binaryPath, dir, { host });
        output.appendLine(`AgentSCM configured host MCP (${res.host}) for ${res.gitRoot}`); await mcp.refresh(); vscode.window.showInformationMessage(`AgentSCM configured host MCP (${res.host}).`);
      } catch (e) { vscode.window.showErrorMessage(`AgentSCM Host Setup failed: ${e instanceof Error ? e.message : String(e)}`); }
    }),
    vscode.commands.registerCommand('agentscm.showStatus', async () => {
      try {
        const out = await ensureCli();
        if (out.mode !== 'binary') { await showCliUnavailable(out.reason); return; }
        const dir = workspaceDir();
        const snap = await readStatus(out.binaryPath, { root: dir ? discoverGitRoot(dir) ?? undefined : undefined });
        if (snap.connections.length === 0) { vscode.window.showInformationMessage('AgentSCM: no connected checkouts.'); return; }
        const lines = snap.connections.map((c) => `${c.repository} (${c.hub}): health=${c.health.state}, coverage=${c.coverage}`);
        output.appendLine(lines.join('\n'));
        vscode.window.showInformationMessage(`AgentSCM: ${lines[0]}`);
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e);
        if (/no client connection for this checkout/i.test(msg)) {
          if ((await vscode.window.showInformationMessage('AgentSCM: this workspace is not connected to a Hub.', 'Connect Workspace')) === 'Connect Workspace') {
            await vscode.commands.executeCommand('agentscm.connect');
          }
          return;
        }
        vscode.window.showErrorMessage(`AgentSCM Status failed: ${msg}`);
      }
    }),
  );
  void ensureCli();
}
export function deactivate(): void {}
