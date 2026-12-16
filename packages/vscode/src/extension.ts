import * as vscode from 'vscode';
import { collectKnownHubs, connectWorkspace, isRemoteHeadless, SignInPrompt, signIn } from './auth';
import { bootstrapBinary, BootstrapOutcome } from './bootstrap';
import { discoverGitRoot, readStatus } from './cli';
import { createUriHandler, validateHubOrigin } from './uriHandler';

export function activate(context: vscode.ExtensionContext): void {
  const output = vscode.window.createOutputChannel('AgentSCM');
  let bootstrapTask: Promise<BootstrapOutcome> | undefined;
  const config = () => {
    const cfg = vscode.workspace.getConfiguration('agentscm');
    return { hubUrl: cfg.get<string>('hubUrl', '').trim(), binaryPath: cfg.get<string>('binaryPath', '').trim(), autoBootstrap: cfg.get<boolean>('autoBootstrap', true) };
  };
  const ensureCli = (): Promise<BootstrapOutcome> => (bootstrapTask ??= bootstrapBinary({ configuredPath: config().binaryPath, autoBootstrap: config().autoBootstrap }).then((res) => {
    output.appendLine(res.mode === 'binary' ? `AgentSCM CLI ready (${res.source}): ${res.binaryPath}` : `AgentSCM CLI unavailable: ${res.reason}`);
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
  const runConnect = async (hubOrigin?: string) => {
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
    if (res.status === 'connected') vscode.window.showInformationMessage(`AgentSCM connected${res.repository ? ` (${res.repository})` : ''}.`);
  };
  context.subscriptions.push(
    output,
    vscode.workspace.onDidChangeConfiguration((e) => {
      if (e.affectsConfiguration('agentscm.binaryPath') || e.affectsConfiguration('agentscm.autoBootstrap')) bootstrapTask = undefined;
    }),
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
      } catch (e) { vscode.window.showErrorMessage(`AgentSCM Sign In failed: ${e instanceof Error ? e.message : String(e)}`); }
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
