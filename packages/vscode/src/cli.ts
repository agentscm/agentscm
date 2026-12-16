import { spawn } from 'node:child_process';
import * as fs from 'node:fs';
import * as path from 'node:path';

export type BindingState = 'current' | 'mismatch' | 'unknown';
export type CredentialKind = 'managed' | 'external';
export type CredentialState = 'available' | 'expired' | 'unknown';
export type Coverage = 'verified' | 'partial' | 'unverified' | 'unknown';
export interface HubBuild { version: string; commit?: string; }
export type HubCheck =
  | { state: 'skipped' }
  | { state: 'valid'; checked_at: number; provider: string; host: string; login: string; expires_at: number; shared_conversation_retention_days?: number; hub_build?: HubBuild }
  | { state: 'rejected' | 'unavailable' | 'invalid_response'; checked_at: number; hub_build?: HubBuild };
export type Health =
  | { state: 'configured' | 'no_usable_token' | 'authenticated' | 'renewal_pending' | 'expired' | 'revoked' | 'unreachable' | 'unknown' }
  | { state: 'renewal_failed'; message: string };
export interface Participation {
  agent: string; state: string; blocker?: string; mcp_verified: boolean; native_verified: boolean; expires_at: number; next_action: string;
}
export interface ConnectionStatus {
  root: string; repository: string; hub: string; agents: string[];
  binding: { state: BindingState; generation?: string };
  credential: { kind: CredentialKind; state: CredentialState; expires_at?: number };
  hub_check: HubCheck; health: Health; coverage: Coverage; recent_participation: Participation[];
  capture_mode?: string; capture_mismatch?: { repository: string; hub: string }; helper_issues: string[];
}
export interface SnapshotV1 { version: 1; snapshot_at: number; connections: ConnectionStatus[]; }
export interface CliResult { status: number | null; stdout: string; stderr: string; timedOut: boolean; }
export type CliRunner = (binaryPath: string, args: string[], opts?: { cwd?: string; timeoutMs?: number; onStderrLine?: (line: string) => void }) => Promise<CliResult>;

const MAX_OUTPUT = 1024 * 1024;
const HEALTH_STATES = new Set(['configured', 'no_usable_token', 'authenticated', 'renewal_pending', 'expired', 'revoked', 'unreachable']);
const COVERAGES = new Set(['verified', 'partial', 'unverified', 'unknown']);
const isObj = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);
const reqObj = (v: unknown, k: string): Record<string, unknown> => { if (!isObj(v)) throw new Error(`invalid snapshot: ${k}`); return v; };
const reqStr = (v: unknown, k: string): string => { if (typeof v !== 'string') throw new Error(`invalid snapshot: ${k}`); return v; };
const reqNum = (v: unknown, k: string): number => { if (typeof v !== 'number' || !Number.isFinite(v)) throw new Error(`invalid snapshot: ${k}`); return v; };
const reqBool = (v: unknown, k: string): boolean => { if (typeof v !== 'boolean') throw new Error(`invalid snapshot: ${k}`); return v; };
const reqArr = (v: unknown, k: string): unknown[] => { if (!Array.isArray(v)) throw new Error(`invalid snapshot: ${k}`); return v; };

function decodeHubCheck(v: unknown): HubCheck {
  const obj = reqObj(v, 'hub_check');
  const state = reqStr(obj.state, 'hub_check.state');
  if (state === 'skipped') return { state };
  const b = obj.hub_build != null ? reqObj(obj.hub_build, 'hub_build') : undefined;
  const hub_build = b ? { version: reqStr(b.version, 'hub_build.version'), ...(b.commit !== undefined ? { commit: reqStr(b.commit, 'hub_build.commit') } : {}) } : undefined;
  if (state === 'valid') {
    return {
      state, checked_at: reqNum(obj.checked_at, 'hub_check.checked_at'), provider: reqStr(obj.provider, 'provider'), host: reqStr(obj.host, 'host'),
      login: reqStr(obj.login, 'login'), expires_at: reqNum(obj.expires_at, 'expires_at'),
      ...(obj.shared_conversation_retention_days !== undefined ? { shared_conversation_retention_days: reqNum(obj.shared_conversation_retention_days, 'retention') } : {}),
      ...(hub_build ? { hub_build } : {}),
    };
  }
  const checked_at = typeof obj.checked_at === 'number' && Number.isFinite(obj.checked_at) ? obj.checked_at : 0;
  if (state === 'rejected' || state === 'unavailable' || state === 'invalid_response') return { state, checked_at, ...(hub_build ? { hub_build } : {}) };
  return { state: 'invalid_response', checked_at, ...(hub_build ? { hub_build } : {}) };
}

export function decodeSnapshot(raw: string | unknown): SnapshotV1 {
  const data = typeof raw === 'string' ? JSON.parse(raw) : raw;
  if (!isObj(data) || data.version !== 1) throw new Error('invalid snapshot: unsupported version');
  const connections = reqArr(data.connections, 'connections').map((item, i) => {
    const c = reqObj(item, `connections[${i}]`);
    const binding = reqObj(c.binding, 'binding');
    const credential = reqObj(c.credential, 'credential');
    const healthObj = reqObj(c.health, 'health');
    const healthState = reqStr(healthObj.state, 'health.state');
    const health: Health = healthState === 'renewal_failed'
      ? { state: 'renewal_failed', message: reqStr(healthObj.message, 'health.message') }
      : ({ state: HEALTH_STATES.has(healthState) ? healthState : 'unknown' } as Health);
    const rawCoverage = reqStr(c.coverage, 'coverage');
    const coverage = (COVERAGES.has(rawCoverage) ? rawCoverage : 'unknown') as Coverage;
    const recent_participation = reqArr(c.recent_participation, 'recent_participation').map((row, j) => {
      const r = reqObj(row, `participation[${j}]`);
      return {
        agent: reqStr(r.agent, 'agent'), state: reqStr(r.state, 'state'),
        ...(r.blocker != null ? { blocker: reqStr(r.blocker, 'blocker') } : {}),
        mcp_verified: reqBool(r.mcp_verified, 'mcp_verified'), native_verified: reqBool(r.native_verified, 'native_verified'),
        expires_at: reqNum(r.expires_at, 'expires_at'), next_action: reqStr(r.next_action, 'next_action'),
      };
    });
    const mm = isObj(c.capture_mismatch) ? { repository: reqStr(c.capture_mismatch.repository, 'mm.repo'), hub: reqStr(c.capture_mismatch.hub, 'mm.hub') } : undefined;
    return {
      root: reqStr(c.root, 'root'), repository: reqStr(c.repository, 'repository'), hub: reqStr(c.hub, 'hub'),
      agents: reqArr(c.agents, 'agents').map((a, idx) => reqStr(a, `agents[${idx}]`)),
      binding: { state: reqStr(binding.state, 'binding.state') as BindingState, ...(binding.generation !== undefined ? { generation: reqStr(binding.generation, 'binding.generation') } : {}) },
      credential: { kind: reqStr(credential.kind, 'credential.kind') as CredentialKind, state: reqStr(credential.state, 'credential.state') as CredentialState, ...(credential.expires_at !== undefined ? { expires_at: reqNum(credential.expires_at, 'credential.expires_at') } : {}) },
      hub_check: decodeHubCheck(c.hub_check), health, coverage: coverage as Coverage, recent_participation,
      ...(c.capture_mode !== undefined ? { capture_mode: reqStr(c.capture_mode, 'capture_mode') } : {}),
      ...(mm ? { capture_mismatch: mm } : {}),
      helper_issues: c.helper_issues === undefined ? [] : reqArr(c.helper_issues, 'helper_issues').map((h, idx) => reqStr(h, `helper_issues[${idx}]`)),
    };
  });
  return { version: 1, snapshot_at: reqNum(data.snapshot_at, 'snapshot_at'), connections };
}

export function discoverGitRoot(startDir: string): string | null {
  let dir = path.resolve(startDir);
  while (true) {
    if (fs.existsSync(path.join(dir, '.git'))) return dir;
    const parent = path.dirname(dir);
    if (parent === dir) return null;
    dir = parent;
  }
}

export const runCli: CliRunner = (binaryPath, args, opts = {}) =>
  new Promise((resolve, reject) => {
    const fullArgs = args[0] === '--no-telemetry' ? args : ['--no-telemetry', ...args];
    const child = spawn(binaryPath, fullArgs, { cwd: opts.cwd, windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '', stderr = '', lineBuf = '', timedOut = false;
    const cap = (s: string, b: Buffer) => s.length >= MAX_OUTPUT ? s : (s + b.toString('utf8')).slice(0, MAX_OUTPUT);
    child.stdout?.on('data', (b: Buffer) => { stdout = cap(stdout, b); });
    child.stderr?.on('data', (b: Buffer) => {
      stderr = cap(stderr, b);
      if (opts.onStderrLine) {
        lineBuf += b.toString('utf8');
        const lines = lineBuf.split(/\r?\n/);
        lineBuf = lines.pop() ?? '';
        for (const l of lines) opts.onStderrLine(l);
      }
    });
    let killTimer: NodeJS.Timeout | undefined;
    const timer = setTimeout(() => { timedOut = true; child.kill('SIGTERM'); killTimer = setTimeout(() => child.kill('SIGKILL'), 1_000); killTimer.unref(); }, opts.timeoutMs ?? 15_000);
    child.on('error', (e) => { clearTimeout(timer); if (killTimer) clearTimeout(killTimer); reject(e); });
    child.on('close', (status) => { clearTimeout(timer); if (killTimer) clearTimeout(killTimer); if (opts.onStderrLine && lineBuf) opts.onStderrLine(lineBuf); resolve({ status, stdout, stderr, timedOut }); });
  });

export async function readStatus(binaryPath: string, opts: { root?: string; offline?: boolean; timeoutMs?: number } = {}, runner: CliRunner = runCli): Promise<SnapshotV1> {
  const rootArgs = opts.root ? ['--root', opts.root] : [];
  let res = await runner(binaryPath, ['client', 'status', opts.offline ? '--offline' : '--check', '--json', ...rootArgs], { timeoutMs: opts.timeoutMs });
  if (opts.offline && res.status !== 0 && /unexpected argument '--offline'/.test(res.stderr)) {
    res = await runner(binaryPath, ['client', 'status', '--json', ...rootArgs], { timeoutMs: opts.timeoutMs });
  }
  if (res.timedOut) throw new Error('agentscm client status timed out');
  if (res.status !== 0) throw new Error(res.stderr.trim() || `agentscm client status exited ${res.status}`);
  return decodeSnapshot(res.stdout);
}
