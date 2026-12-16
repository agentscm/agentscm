import { CliRunner, discoverGitRoot, readStatus, runCli } from './cli';
import { validateHubOrigin } from './uriHandler';

const LOGIN_TIMEOUT_MS = 300_000;
export interface SignInPrompt { url: string; code?: string; }

export function isRemoteHeadless(env: NodeJS.ProcessEnv = process.env, remoteName?: string, platform: string = process.platform): boolean {
  if (env.AGENTSCM_NO_BROWSER || env.SSH_CONNECTION || env.SSH_TTY || (remoteName && remoteName !== 'wsl')) return true;
  return platform === 'linux' && !env.DISPLAY && !env.WAYLAND_DISPLAY;
}

const ALLOWED_FORGE_HOSTS = new Set(['github.com', 'gitlab.com']);

export function isAllowedSignInUrl(raw: string, hubOrigin?: string): boolean {
  let u: URL;
  try { u = new URL(raw); } catch { return false; }
  if (u.username || u.password) return false;
  if (u.protocol === 'http:') return u.hostname === '127.0.0.1' && u.port !== '';
  if (u.protocol !== 'https:') return false;
  if (ALLOWED_FORGE_HOSTS.has(u.hostname)) return true;
  if (hubOrigin) return u.origin === hubOrigin;
  return u.hostname.endsWith('.agentscm.dev');
}

export function extractSignInPrompt(line: string, prevCode?: string, hubOrigin?: string): { prompt?: SignInPrompt; pendingCode?: string } {
  const codeMatch = /\b(?:verify|enter the) code ([A-Za-z0-9-]{4,32})\b/i.exec(line);
  const code = codeMatch?.[1] ?? prevCode;
  const trimmed = line.trim();
  const urlMatch = /^(https:\/\/\S+|http:\/\/127\.0\.0\.1:\d+\S*)$/.exec(trimmed)
    ?? (/\benter the code\b/i.test(trimmed) ? /(https:\/\/\S+|http:\/\/127\.0\.0\.1:\d+\S*)/.exec(trimmed) : null);
  if (urlMatch) {
    const candidate = urlMatch[1]!.replace(/[:),.;]+$/, '');
    if (isAllowedSignInUrl(candidate, hubOrigin)) {
      return { prompt: { url: candidate, ...(code ? { code } : {}) } };
    }
  }
  return codeMatch ? { pendingCode: codeMatch[1] } : {};
}

export async function collectKnownHubs(binaryPath: string | undefined, configuredHubUrl: string | undefined, runner: CliRunner = runCli): Promise<string[]> {
  const hubs = new Set<string>();
  const add = (raw?: string) => { const c = raw ? validateHubOrigin(raw.trim()) : null; if (c?.ok) hubs.add(c.origin); };
  add(configuredHubUrl);
  if (!binaryPath) return [...hubs];
  try { for (const conn of (await readStatus(binaryPath, { offline: true, timeoutMs: 5_000 }, runner)).connections) add(conn.hub); } catch {}
  try {
    const s = await runner(binaryPath, ['hub', 'sessions', 'list'], { timeoutMs: 5_000 });
    if (s.status === 0) for (const l of s.stdout.split(/\r?\n/)) add(l.trim().split(/\s+/)[0]);
  } catch {}
  return [...hubs];
}

function promptWatcher(hubOrigin: string, onPrompt?: (p: SignInPrompt) => void) {
  let pendingCode: string | undefined;
  return (line: string) => {
    const parsed = extractSignInPrompt(line, pendingCode, hubOrigin);
    if (parsed.pendingCode) pendingCode = parsed.pendingCode;
    if (parsed.prompt) { pendingCode = undefined; onPrompt?.(parsed.prompt); }
  };
}

export async function signIn(binaryPath: string, hubOrigin: string, opts: { useDevice?: boolean; onPrompt?: (p: SignInPrompt) => void; runner?: CliRunner } = {}): Promise<void> {
  const checked = validateHubOrigin(hubOrigin);
  if (!checked.ok) throw new Error(checked.reason);
  const args = ['hub', 'login', '--hub', checked.origin, ...(opts.useDevice ? ['--device'] : [])];
  const res = await (opts.runner ?? runCli)(binaryPath, args, { timeoutMs: LOGIN_TIMEOUT_MS, onStderrLine: promptWatcher(checked.origin, opts.onPrompt) });
  if (res.timedOut) throw new Error('Hub sign-in timed out');
  if (res.status !== 0) throw new Error(res.stderr.trim() || `hub login exited ${res.status}`);
}

async function hasValidSession(binaryPath: string, hubOrigin: string, runner: CliRunner): Promise<boolean> {
  const res = await runner(binaryPath, ['hub', 'sessions', 'list'], { timeoutMs: 5_000 });
  return res.status === 0 && res.stdout.split(/\r?\n/).some((l) => l.trim().split(/\s+/)[0] === hubOrigin && !/\bexpired=\d+/.test(l));
}

async function isCheckoutConnectedTo(binaryPath: string, gitRoot: string, hubOrigin: string, runner: CliRunner): Promise<boolean> {
  try {
    const snap = await readStatus(binaryPath, { root: gitRoot, offline: true, timeoutMs: 5_000 }, runner);
    return snap.connections.some((c) => { const n = validateHubOrigin(c.hub); return n.ok && n.origin === hubOrigin; });
  } catch { return false; }
}

export async function connectWorkspace(
  binaryPath: string,
  workspaceDir: string,
  opts: { hubOrigin?: string; useDevice?: boolean; onPrompt?: (p: SignInPrompt) => void; confirmReplace?: (h: string) => Promise<boolean>; resolveHubOrigin?: () => Promise<string | undefined>; runner?: CliRunner } = {},
): Promise<{ hub: string; repository?: string; status: 'connected' | 'cancelled' }> {
  const gitRoot = discoverGitRoot(workspaceDir);
  if (!gitRoot) throw new Error('Open a Git repository folder before connecting AgentSCM.');
  const runner = opts.runner ?? runCli;
  if (!opts.hubOrigin) {
    const auto = await runner(binaryPath, ['client', 'auto-connect', '--root', gitRoot]);
    if (auto.status === 0) {
      let parsed: { result?: string; repository?: string; message?: string } = {};
      try { parsed = JSON.parse(auto.stdout.trim()) as typeof parsed; } catch {}
      if (parsed.result === 'connected') return { hub: 'auto-connected', repository: parsed.repository, status: 'connected' };
      if (parsed.result === 'refused' && !opts.resolveHubOrigin) throw new Error(parsed.message || 'auto-connect was refused');
    }
  }
  const targetHub = opts.hubOrigin ?? (await opts.resolveHubOrigin?.());
  if (!targetHub) return { hub: '', status: 'cancelled' };
  const checked = validateHubOrigin(targetHub);
  if (!checked.ok) throw new Error(checked.reason);
  if (opts.useDevice && !(await hasValidSession(binaryPath, checked.origin, runner)) && !(await isCheckoutConnectedTo(binaryPath, gitRoot, checked.origin, runner))) {
    await signIn(binaryPath, checked.origin, { useDevice: true, onPrompt: opts.onPrompt, runner });
  }
  const runOpts = { timeoutMs: LOGIN_TIMEOUT_MS, onStderrLine: promptWatcher(checked.origin, opts.onPrompt) };
  let res = await runner(binaryPath, ['client', 'connect', '--hub', checked.origin, '--root', gitRoot], runOpts);
  if (res.status !== 0 && /not signed in|hub login|hub session expired|no saved session|saved hub sign-in has expired|can't sign in again/i.test(res.stderr)) {
    await signIn(binaryPath, checked.origin, { useDevice: opts.useDevice, onPrompt: opts.onPrompt, runner });
    res = await runner(binaryPath, ['client', 'connect', '--hub', checked.origin, '--root', gitRoot], runOpts);
  }
  if (res.status !== 0 && /--replace/.test(res.stderr) && opts.confirmReplace) {
    if (!(await opts.confirmReplace(checked.origin))) return { hub: checked.origin, status: 'cancelled' };
    res = await runner(binaryPath, ['client', 'connect', '--hub', checked.origin, '--root', gitRoot, '--replace'], runOpts);
  }
  if (res.timedOut) throw new Error('agentscm client connect timed out');
  if (res.status !== 0) throw new Error(res.stderr.trim() || `client connect exited ${res.status}`);
  return { hub: checked.origin, status: 'connected' };
}
