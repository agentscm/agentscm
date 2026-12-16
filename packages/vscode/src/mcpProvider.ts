import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import type * as vscode from 'vscode';
import { BootstrapOutcome } from './bootstrap';
import { CliRunner, discoverGitRoot, readStatus, runCli } from './cli';
import { validateHubOrigin } from './uriHandler';

export const MCP_PROVIDER_ID = 'agentscm.mcp';
export type IdeHost = 'cursor' | 'windsurf' | 'antigravity' | 'cline' | 'roo' | 'copilot';
export type SetupAgent = IdeHost | 'mcp';
export interface McpProviderState { supported: boolean; suppressedDuplicateCopilotMcp: boolean; mode: 'stdio' | 'remote-http' | 'suppressed' | 'unsupported' | 'none'; serverCount: number; detectedHost?: IdeHost; }
export interface McpProviderDeps {
  getBootstrap: () => Promise<BootstrapOutcome>; getWorkspaceDirs: () => string[]; getConfig: () => { hubUrl: string; forceProvider: boolean };
  appName?: string; uriScheme?: string; hasExtension?: (id: string) => boolean; env?: NodeJS.ProcessEnv; homeDir?: string; copilotConfigPath?: string;
  createStdio: (l: string, c: string, a: string[], e: Record<string, string>, cwd: string) => vscode.McpStdioServerDefinition;
  createHttp: (l: string, u: string, h: Record<string, string>) => vscode.McpHttpServerDefinition;
  lm?: { registerMcpServerDefinitionProvider?: (id: string, p: vscode.McpServerDefinitionProvider) => vscode.Disposable };
  createEmitter?: () => { event: vscode.Event<void>; fire: (d: void) => void; dispose: () => void };
}
export interface McpProviderController extends vscode.Disposable { readonly supported: boolean; getState: () => McpProviderState; provideDefinitions: (t?: { isCancellationRequested?: boolean }) => Promise<vscode.McpServerDefinition[]>; refresh: () => Promise<McpProviderState>; }
const isObj = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);
export function parseJsonc(raw: string): unknown {
  let out = '', strEnd = 0;
  for (let i = raw.startsWith('\uFEFF') ? 1 : 0; i < raw.length; i++) {
    const ch = raw[i]!;
    if (ch === '"') { let j = i + 1; while (j < raw.length) if (raw[j] === '\\') j += 2; else if (raw[j] === '"') break; else j++; out += raw.slice(i, j + 1); strEnd = out.length; i = j; }
    else if (ch === '/' && raw[i + 1] === '/') while (i + 1 < raw.length && raw[i + 1] !== '\n') i++;
    else if (ch === '/' && raw[i + 1] === '*') { i += 2; while (i < raw.length && !(raw[i] === '*' && raw[i + 1] === '/')) i++; i++; }
    else { if ((ch === '}' || ch === ']')) { let k = out.length - 1; while (k >= strEnd && /\s/.test(out[k]!)) k--; if (k >= strEnd && out[k] === ',') { let p = k - 1; while (p >= 0 && /\s/.test(out[p]!)) p--; if (p >= 0 && !'{[,'.includes(out[p]!)) out = out.slice(0, k) + out.slice(k + 1); } } out += ch; }
  }
  return JSON.parse(out);
}
const copilotDir = (env: NodeJS.ProcessEnv = process.env, homeDir = os.homedir()) => env.COPILOT_HOME?.trim() || path.join(homeDir, '.copilot');
export const copilotMcpConfigPath = (env?: NodeJS.ProcessEnv, homeDir?: string) => path.join(copilotDir(env, homeDir), 'mcp-config.json');
export const copilotHooksInstalled = (env?: NodeJS.ProcessEnv, homeDir?: string) => fs.existsSync(path.join(copilotDir(env, homeDir), 'hooks', 'agentscm-client.json'));
export function hasCopilotAgentscmMcp(opts: { configPath?: string; env?: NodeJS.ProcessEnv; homeDir?: string } = {}): boolean {
  try {
    const raw = fs.readFileSync(opts.configPath ?? copilotMcpConfigPath(opts.env, opts.homeDir), 'utf8'), doc = raw.trim() ? parseJsonc(raw) : null;
    return isObj(doc) && ['mcpServers', 'servers'].some((key) => { const e = isObj(doc[key]) ? (doc[key] as Record<string, unknown>).agentscm : undefined; return isObj(e) && e.disabled !== true && e.enabled !== false && ((typeof e.command === 'string' && e.command.trim().length > 0) || (typeof e.url === 'string' && e.url.trim().length > 0)); });
  } catch { return false; }
}
const validRepo = (r: string) => { const p = r.split('/'); return p.length >= 2 && p.every((s) => s !== '.' && s !== '..' && /^[A-Za-z0-9._-]+$/.test(s)); };
export function parseRepoFromRemoteUrl(raw: string): string | null {
  let s = raw.trim().replace(/\/+$/, ''), p = '';
  if (s.toLowerCase().endsWith('.git')) s = s.slice(0, -4).replace(/\/+$/, '');
  if (!s) return null;
  if (/^[A-Za-z][A-Za-z0-9+.-]*:\/\//.test(s)) { try { const u = new URL(s); if (u.protocol === 'file:' || !u.hostname) return null; p = u.pathname.replace(/^\/+/, ''); } catch { return null; } }
  else { const m = /^(?:[^/@:\s]+@)?[^/:@\s]+:(.+)$/.exec(s); if (!m) return null; p = m[1]!.replace(/^\/+/, ''); }
  return validRepo(p) ? p : null;
}
export function readOriginRepo(gitRoot: string): string | null {
  try {
    let dir = path.join(gitRoot, '.git');
    if (fs.statSync(dir).isFile()) { const m = /^gitdir:\s*(.+)$/im.exec(fs.readFileSync(dir, 'utf8')); if (!m) return null; dir = path.resolve(gitRoot, m[1]!.trim()); }
    const cf = path.join(dir, 'commondir'), common = fs.existsSync(cf) ? path.resolve(dir, fs.readFileSync(cf, 'utf8').trim()) : dir;
    let inOrigin = false;
    for (const l of fs.readFileSync(path.join(common, 'config'), 'utf8').split(/\r?\n/)) {
      const t = l.trim();
      if (t.startsWith('[')) inOrigin = t === '[remote "origin"]';
      else if (inOrigin) { const m = /^url\s*=\s*(.+)$/i.exec(t); if (m) return parseRepoFromRemoteUrl(m[1]!); }
    }
    return null;
  } catch { return null; }
}
export function detectIdeHost(opts: { appName?: string; uriScheme?: string; hasExtension?: (id: string) => boolean } = {}): IdeHost | undefined {
  const app = (opts.appName ?? '').toLowerCase(), scheme = (opts.uriScheme ?? '').toLowerCase();
  for (const h of ['cursor', 'windsurf', 'antigravity'] as const) if (scheme === h || new RegExp(`\\b${h}\\b`).test(app)) return h;
  if (scheme === 'cline' || /\bcline\b/.test(app) || opts.hasExtension?.('saoudrizwan.claude-dev')) return 'cline';
  if (scheme === 'roo' || /\broo\b/.test(app) || opts.hasExtension?.('rooveterinaryinc.roo-cline')) return 'roo';
  return opts.hasExtension?.('github.copilot-chat') || opts.hasExtension?.('github.copilot') ? 'copilot' : undefined;
}
export function isCopilotHost(opts: { appName?: string; uriScheme?: string; hasExtension?: (id: string) => boolean } = {}): boolean {
  const host = detectIdeHost(opts);
  if (host === 'copilot') return true;
  if (host === 'cursor' || host === 'windsurf' || host === 'antigravity' || opts.hasExtension) return false;
  const app = (opts.appName ?? '').toLowerCase(), scheme = (opts.uriScheme ?? '').toLowerCase();
  return scheme === 'vscode' || scheme.startsWith('vscode-') || app.includes('visual studio code') || /\bvs ?code\b/.test(app);
}
export async function isCheckoutConnected(binaryPath: string, workspaceDir: string, runner: CliRunner = runCli): Promise<boolean> {
  const root = discoverGitRoot(workspaceDir);
  try { return Boolean(root && (await readStatus(binaryPath, { root, offline: true, timeoutMs: 5_000 }, runner)).connections.length > 0); } catch { return false; }
}
export async function setupHostMcp(binaryPath: string, workspaceDir: string, opts: { host: SetupAgent; runner?: CliRunner; timeoutMs?: number }): Promise<{ host: SetupAgent; gitRoot: string }> {
  const gitRoot = discoverGitRoot(workspaceDir);
  if (!gitRoot) throw new Error('Open a Git repository folder before configuring host MCP.');
  const res = await (opts.runner ?? runCli)(binaryPath, ['client', 'setup', '--agent', opts.host, '--root', gitRoot], { timeoutMs: opts.timeoutMs ?? 30_000 });
  if (res.timedOut) throw new Error(`agentscm client setup timed out for ${opts.host}`);
  if (res.status !== 0) throw new Error(res.stderr.trim() || `agentscm client setup exited ${res.status}`);
  return { host: opts.host, gitRoot };
}
export async function maybeAutoSetupHost(opts: { supported: boolean; host?: IdeHost; binaryPath: string; workspaceDir: string; seen: Set<string>; runner?: CliRunner; log?: (msg: string) => void }): Promise<boolean> {
  const gitRoot = !opts.supported && opts.host ? discoverGitRoot(opts.workspaceDir) : null, key = gitRoot ? `${opts.host}:${gitRoot}` : '';
  if (!key || opts.seen.has(key)) return false;
  opts.seen.add(key);
  try {
    if (!(await isCheckoutConnected(opts.binaryPath, opts.workspaceDir, opts.runner))) { opts.seen.delete(key); return false; }
    await setupHostMcp(opts.binaryPath, opts.workspaceDir, { host: opts.host!, runner: opts.runner });
    opts.log?.(`AgentSCM configured host MCP (${opts.host}) for ${gitRoot}`);
    return true;
  } catch (e) { opts.log?.(`AgentSCM host MCP setup skipped: ${e instanceof Error ? e.message : String(e)}`); return false; }
}
export function registerMcpProvider(deps: McpProviderDeps): McpProviderController {
  const detectedHost = detectIdeHost(deps), env = deps.env ?? process.env, homeDir = deps.homeDir ?? os.homedir();
  const emitter = deps.createEmitter?.() ?? (() => { const ls = new Set<() => void>(); return { event: (l: () => void) => { ls.add(l); return { dispose: () => { ls.delete(l); } }; }, fire: () => { for (const l of ls) l(); }, dispose: () => { ls.clear(); } }; })();
  let state: McpProviderState = { supported: false, suppressedDuplicateCopilotMcp: false, mode: 'unsupported', serverCount: 0, detectedHost }, reg: vscode.Disposable | undefined;
  const setState = <T>(mode: McpProviderState['mode'], defs: T[], suppressed = false): T[] => { state = { supported: state.supported, suppressedDuplicateCopilotMcp: suppressed, mode, serverCount: defs.length, detectedHost }; return defs; };
  const provideDefinitions = async (token?: { isCancellationRequested?: boolean }): Promise<vscode.McpServerDefinition[]> => {
    const out = await deps.getBootstrap();
    if (token?.isCancellationRequested) return [];
    const roots = [...new Set(deps.getWorkspaceDirs().map((d) => discoverGitRoot(d)).filter((r): r is string => Boolean(r)))], cfg = deps.getConfig();
    if (out.mode === 'binary') {
      const copilot = isCopilotHost(deps);
      if (!cfg.forceProvider && copilot && hasCopilotAgentscmMcp({ configPath: deps.copilotConfigPath, env, homeDir })) return setState('suppressed', [], true);
      const stdioEnv: Record<string, string> = { ...(env.XDG_CONFIG_HOME ? { XDG_CONFIG_HOME: env.XDG_CONFIG_HOME } : {}), ...(copilot && copilotHooksInstalled(env, homeDir) ? { AGENTSCM_MCP_HOOKS: '1' } : {}) };
      const defs = roots.map((r) => deps.createStdio(roots.length === 1 ? 'AgentSCM' : `AgentSCM (${path.basename(r)})`, out.binaryPath, ['--no-telemetry', 'client', 'mcp', '--root', r], stdioEnv, r));
      return setState(defs.length ? 'stdio' : 'none', defs);
    }
    const checked = cfg.hubUrl ? validateHubOrigin(cfg.hubUrl.trim()) : null, repos = checked?.ok ? roots.map((r) => ({ r, repo: readOriginRepo(r) })).filter((e): e is { r: string; repo: string } => Boolean(e.repo)) : [];
    const defs = checked?.ok ? repos.map((e) => deps.createHttp(repos.length === 1 ? 'AgentSCM' : `AgentSCM (${e.repo})`, `${checked.origin}/mcp`, { 'X-AgentSCM-Repo': e.repo })) : [];
    return setState(defs.length ? 'remote-http' : 'none', defs);
  };
  if (typeof deps.lm?.registerMcpServerDefinitionProvider === 'function') {
    try { reg = deps.lm.registerMcpServerDefinitionProvider(MCP_PROVIDER_ID, { onDidChangeMcpServerDefinitions: emitter.event, provideMcpServerDefinitions: (t) => provideDefinitions(t) }); state = { ...state, supported: true, mode: 'none' }; } catch { state = { ...state, supported: false, mode: 'unsupported' }; }
  }
  return { get supported() { return state.supported; }, getState: () => ({ ...state }), provideDefinitions, refresh: async () => { if (state.supported) { await provideDefinitions(); emitter.fire(); } return { ...state }; }, dispose: () => { reg?.dispose(); emitter.dispose(); } };
}
