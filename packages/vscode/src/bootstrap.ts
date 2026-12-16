import { spawnSync } from 'node:child_process';
import * as crypto from 'node:crypto';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';

export const REPO = 'agentscm/agentscm';
export const DEFAULT_CLI_VERSION = '0.17.0';
const SUMS_MAX = 64 * 1024;
const BINARY_MAX = 200 * 1024 * 1024;
const BUDGET_MS = 120_000;

export const TARGETS: Readonly<Record<string, string>> = {
  'linux/x64': 'x86_64-unknown-linux-musl',
  'linux/arm64': 'aarch64-unknown-linux-musl',
  'darwin/x64': 'x86_64-apple-darwin',
  'darwin/arm64': 'aarch64-apple-darwin',
  'win32/x64': 'x86_64-pc-windows-msvc',
};

export const targetFor = (platform: string, arch: string): string | null =>
  Object.hasOwn(TARGETS, `${platform}/${arch}`) ? TARGETS[`${platform}/${arch}`]! : null;
export const assetNameFor = (target: string): string =>
  `agentscm-${target}${target.endsWith('-windows-msvc') ? '.exe' : ''}`;
export const installNames = (version: string, platform: string) =>
  platform === 'win32'
    ? { versioned: `agentscm-${version}.exe`, latest: 'agentscm.exe', symlink: false }
    : { versioned: `agentscm-${version}`, latest: 'agentscm', symlink: true };
export const urlFor = (version: string, asset: string): string =>
  `https://github.com/${REPO}/releases/download/v${version}/${asset}`;

export function parseSums(text: string, target: string): string {
  const asset = assetNameFor(target);
  const hashes: string[] = [];
  for (const line of text.replace(/\r?\n$/, '').split(/\r?\n/)) {
    const m = /^([0-9a-f]{64}) {2}(agentscm-[a-z0-9_-]+(?:\.exe)?)$/.exec(line);
    if (!m) throw new Error('SHA256SUMS has a malformed line');
    if (m[2] === asset) hashes.push(m[1]!);
  }
  if (hashes.length !== 1) throw new Error(`SHA256SUMS must list ${asset} exactly once`);
  return hashes[0]!;
}

export const sha256File = (file: string): string =>
  crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
export const matchesSha256 = (file: string, expected: string): boolean => sha256File(file) === expected;

function isExecutableFile(filePath: string, platform: string): boolean {
  try {
    if (!fs.statSync(filePath).isFile()) return false;
    if (platform !== 'win32') fs.accessSync(filePath, fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

export type BinaryResolution = { found: true; binaryPath: string; source: 'setting' | 'path' | 'managed' } | { found: false; reason: string };

export function resolveExistingBinary(opts: { configuredPath?: string; env?: NodeJS.ProcessEnv; homeDir?: string; platform?: string } = {}): BinaryResolution {
  const env = opts.env ?? process.env;
  const homeDir = opts.homeDir ?? os.homedir();
  const platform = opts.platform ?? process.platform;
  const binName = platform === 'win32' ? 'agentscm.exe' : 'agentscm';
  const configured = opts.configuredPath?.trim() ?? '';
  if (configured) {
    const expanded = configured.startsWith(`~${path.sep}`) || configured.startsWith('~/') ? path.join(homeDir, configured.slice(2)) : configured;
    return path.isAbsolute(expanded) && isExecutableFile(expanded, platform)
      ? { found: true, binaryPath: expanded, source: 'setting' }
      : { found: false, reason: 'configured agentscm.binaryPath does not exist or is not executable' };
  }
  const pathDirs = (env.PATH ?? env.Path ?? '').split(path.delimiter).filter(Boolean);
  const stdDirs = platform === 'win32'
    ? [path.join(env.ProgramFiles ?? 'C:\\Program Files', 'agentscm'), path.join(env['ProgramFiles(x86)'] ?? 'C:\\Program Files (x86)', 'agentscm'), path.join(env.LOCALAPPDATA ?? path.join(homeDir, 'AppData', 'Local'), 'agentscm', 'bin')]
    : ['/usr/local/bin', '/opt/homebrew/bin', path.join(homeDir, '.local', 'bin')];
  for (const dir of new Set([...pathDirs, ...stdDirs])) {
    const candidate = path.join(dir, binName);
    if (isExecutableFile(candidate, platform)) return { found: true, binaryPath: candidate, source: 'path' };
  }
  const managed = path.join(homeDir, '.agentscm', 'bin', binName);
  return isExecutableFile(managed, platform) ? { found: true, binaryPath: managed, source: 'managed' } : { found: false, reason: 'agentscm binary not found locally' };
}

type FetchLike = (url: string, init?: RequestInit) => Promise<Response>;

async function downloadTo(url: string, maxBytes: number, onChunk: (c: Uint8Array) => void, fetchImpl: FetchLike, signal: AbortSignal): Promise<void> {
  if (!url.startsWith('https://')) throw new Error('download requires https://');
  const res = await fetchImpl(url, { signal });
  if (!res.url.startsWith('https://')) throw new Error('download redirected to a non-https URL');
  if (!res.ok || !res.body) throw new Error(`download failed (HTTP ${res.status}): ${url}`);
  let total = 0;
  for await (const chunk of res.body) {
    total += chunk.byteLength;
    if (total > maxBytes) throw new Error(`download exceeds ${maxBytes} byte limit`);
    onChunk(chunk);
  }
}

export function verifyProvenanceIfRequired(file: string, version: string, env: NodeJS.ProcessEnv = process.env, run: typeof spawnSync = spawnSync): void {
  const requireProvenance = env.AGENTSCM_REQUIRE_PROVENANCE === '1';
  const auth = run('gh', ['auth', 'status', '--hostname', 'github.com'], { stdio: 'ignore', timeout: 30_000 });
  if (auth.error || auth.status !== 0) {
    if (requireProvenance) throw new Error('AGENTSCM_REQUIRE_PROVENANCE=1 but gh is not signed in to github.com');
    return;
  }
  const v = run('gh', ['attestation', 'verify', file, '--repo', REPO, '--signer-workflow', `${REPO}/.github/workflows/release.yml`, '--source-ref', `refs/tags/v${version}`, '--deny-self-hosted-runners'], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], env: { ...env, GH_HOST: 'github.com' } });
  if (v.error || v.status !== 0) throw new Error('build provenance verification failed');
}

export async function installReleaseBinary(opts: { version?: string; homeDir?: string; platform?: string; arch?: string; env?: NodeJS.ProcessEnv; fetchImpl?: FetchLike; runSync?: typeof spawnSync; timeoutMs?: number } = {}): Promise<{ binaryPath: string; versionedPath: string; version: string }> {
  const version = opts.version ?? DEFAULT_CLI_VERSION;
  if (!/^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?$/.test(version)) throw new Error('invalid release version');
  const platform = opts.platform ?? process.platform;
  const arch = opts.arch ?? process.arch;
  const target = targetFor(platform, arch);
  if (!target) throw new Error(`no AgentSCM release binary for ${platform}/${arch}`);
  const homeDir = opts.homeDir ?? os.homedir(), env = opts.env ?? process.env, fetchImpl = opts.fetchImpl ?? fetch;
  const signal = AbortSignal.timeout(opts.timeoutMs ?? BUDGET_MS);
  const sumParts: Uint8Array[] = [];
  await downloadTo(urlFor(version, 'SHA256SUMS'), SUMS_MAX, (c) => sumParts.push(c), fetchImpl, signal);
  const expected = parseSums(Buffer.concat(sumParts).toString('utf8'), target);

  const dir = path.join(homeDir, '.agentscm', 'bin');
  const names = installNames(version, platform);
  const versionedPath = path.join(dir, names.versioned);
  const linkPath = path.join(dir, names.latest);
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  if (platform !== 'win32') fs.chmodSync(dir, 0o700);
  const existingLink = fs.lstatSync(linkPath, { throwIfNoEntry: false });
  if (names.symlink && existingLink && !existingLink.isSymbolicLink()) throw new Error(`${linkPath} exists and is not a symlink`);

  const rand = crypto.randomBytes(6).toString('hex');
  if (fs.existsSync(versionedPath)) {
    if (!matchesSha256(versionedPath, expected)) throw new Error(`${versionedPath} checksum mismatch; delete it and retry`);
    verifyProvenanceIfRequired(versionedPath, version, env, opts.runSync);
  } else {
    const tmp = path.join(dir, `.agentscm-${version}-${rand}.tmp`);
    try {
      const fd = fs.openSync(tmp, 'wx', 0o700);
      try { await downloadTo(urlFor(version, assetNameFor(target)), BINARY_MAX, (c) => fs.writeSync(fd, c), fetchImpl, signal); } finally { fs.closeSync(fd); }
      if (!matchesSha256(tmp, expected)) throw new Error('checksum mismatch; nothing was installed');
      verifyProvenanceIfRequired(tmp, version, env, opts.runSync);
      if (platform !== 'win32') fs.chmodSync(tmp, 0o755);
      fs.renameSync(tmp, versionedPath);
    } finally { fs.rmSync(tmp, { force: true }); }
  }

  const tmpLink = path.join(dir, `.agentscm-link-${rand}`);
  let activePath = linkPath;
  try {
    if (names.symlink) {
      fs.symlinkSync(path.basename(versionedPath), tmpLink);
      fs.renameSync(tmpLink, linkPath);
    } else {
      try {
        fs.copyFileSync(versionedPath, tmpLink);
        fs.renameSync(tmpLink, linkPath);
      } catch (err) {
        const code = (err as NodeJS.ErrnoException).code;
        if (code !== 'EPERM' && code !== 'EBUSY' && code !== 'EACCES') throw err;
        activePath = versionedPath;
      }
    }
  } finally { fs.rmSync(tmpLink, { force: true }); }
  return { binaryPath: activePath, versionedPath, version };
}

export type BootstrapOutcome = { mode: 'binary'; binaryPath: string; source: 'setting' | 'path' | 'managed' | 'downloaded'; version?: string } | { mode: 'remote-mcp-fallback'; reason: string };

export async function bootstrapBinary(opts: { configuredPath?: string; autoBootstrap?: boolean; version?: string; homeDir?: string; platform?: string; arch?: string; env?: NodeJS.ProcessEnv; fetchImpl?: FetchLike } = {}): Promise<BootstrapOutcome> {
  const resolved = resolveExistingBinary(opts);
  if (resolved.found) return { mode: 'binary', binaryPath: resolved.binaryPath, source: resolved.source };
  if (opts.configuredPath?.trim()) return { mode: 'remote-mcp-fallback', reason: resolved.reason };
  if (opts.autoBootstrap === false) return { mode: 'remote-mcp-fallback', reason: 'autoBootstrap disabled and binary not found' };
  try {
    const installed = await installReleaseBinary(opts);
    return { mode: 'binary', binaryPath: installed.binaryPath, source: 'downloaded', version: installed.version };
  } catch (err) {
    return { mode: 'remote-mcp-fallback', reason: err instanceof Error ? err.message : String(err) };
  }
}
