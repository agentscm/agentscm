'use strict';
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const REPO = 'agentscm/agentscm';
const SUMS_MAX = 64 * 1024;
const BINARY_MAX = 200 * 1024 * 1024;
const VERIFY_OUTPUT_MAX = 1024 * 1024;
const BUDGET_MS = 600_000; // overall, for both downloads

const BASE_NOTICE_TEXT = 'npx agentscm downloads the release binary from GitHub Releases and checks its SHA-256 checksum before it runs; no install scripts.';
const NOTICE_TEXT = `${BASE_NOTICE_TEXT} Usage reporting is off until you run \`agentscm telemetry on\`.`;
const TELEMETRY_MAX = 128 * 1024;

function telemetryEnabled(env = process.env, home = os.homedir()) {
  const configRoot = env.XDG_CONFIG_HOME || path.join(env.HOME || env.USERPROFILE || home, '.config');
  const file = path.join(configRoot, 'agentscm', 'telemetry.json');
  try {
    const stat = fs.statSync(file);
    if (!stat.isFile() || stat.size > TELEMETRY_MAX) return false;
    return JSON.parse(fs.readFileSync(file, 'utf8'))?.preference === 'on';
  } catch {
    return false;
  }
}

const noticeText = (env = process.env, home = os.homedir()) =>
  telemetryEnabled(env, home) ? BASE_NOTICE_TEXT : NOTICE_TEXT;

const TARGETS = {
  'linux/x64': 'x86_64-unknown-linux-musl',
  'linux/arm64': 'aarch64-unknown-linux-musl',
  'darwin/x64': 'x86_64-apple-darwin',
  'darwin/arm64': 'aarch64-apple-darwin',
  'win32/x64': 'x86_64-pc-windows-msvc',
};

const targetFor = (platform, arch) => Object.hasOwn(TARGETS, `${platform}/${arch}`) ? TARGETS[`${platform}/${arch}`] : null;

// The release asset for a target; the Windows binary carries an .exe suffix.
const assetNameFor = (target) => `agentscm-${target}${target.endsWith('-windows-msvc') ? '.exe' : ''}`;

// File names in the install dir. Windows has no unprivileged symlinks, so "latest" is a copy there.
const installNames = (version, platform) => platform === 'win32'
  ? { versioned: `agentscm-${version}.exe`, latest: 'agentscm.exe', symlink: false }
  : { versioned: `agentscm-${version}`, latest: 'agentscm', symlink: true };

// The download host is fixed on purpose: no env var or flag may change it.
const urlFor = (version, asset) => `https://github.com/${REPO}/releases/download/v${version}/${asset}`;

// A bare `npx agentscm` or a leading flag starts the setup guide; any other first argument is a subcommand.
// The binary's own top-level flags pass through; any other leading flag goes to the setup guide.
const TOP_LEVEL_FLAGS = new Set(['--version', '-V', '--help', '-h']);
const launchArgs = (args) =>
  args.length === 0 || (args[0].startsWith('-') && !TOP_LEVEL_FLAGS.has(args[0])) ? ['quickstart', ...args] : args;

const verifiedInstallEnv = (environment = process.env) => ({
  ...environment,
  AGENTSCM_VERIFIED_INSTALL: '1',
});

// Strict: every line must be `<64 lowercase hex>  agentscm-<target>[.exe]`, and the asset appears exactly once.
function parseSums(text, target) {
  const hashes = [];
  for (const line of text.replace(/\n$/, '').split('\n')) {
    const m = /^([0-9a-f]{64}) {2}(agentscm-[a-z0-9_-]+(?:\.exe)?)$/.exec(line);
    if (!m) throw new Error('SHA256SUMS has a malformed line');
    if (m[2] === assetNameFor(target)) hashes.push(m[1]);
  }
  if (hashes.length !== 1) throw new Error(`SHA256SUMS must list ${assetNameFor(target)} exactly once`);
  return hashes[0];
}

const sha256File = (file) => crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
const matches = (file, expected) => sha256File(file) === expected;

async function download(url, max, onChunk, signal) {
  const res = await fetch(url, { signal });
  if (!res.url.startsWith('https://')) throw new Error('download redirected to a non-https URL');
  if (!res.ok) throw new Error(`download failed (HTTP ${res.status}): ${url}`);
  let total = 0;
  for await (const chunk of res.body) {
    total += chunk.length;
    if (total > max) throw new Error(`download exceeds the ${max} byte limit: ${url}`);
    onChunk(chunk);
  }
}

// Checksums shipped inside the npm package come from the attested build artifact, not the release assets (see docs/install.md).
function localSums(pkgDir) {
  try {
    return fs.readFileSync(path.join(pkgDir, 'SHA256SUMS'), 'utf8');
  } catch (err) {
    if (err.code === 'ENOENT') return null;
    throw err;
  }
}

// Pinned to this repository's release workflow and tag, so a binary attested by any other workflow fails.
const ghVerifyArgs = (file, version) => [
  'attestation', 'verify', file, '--repo', REPO,
  '--signer-workflow', `${REPO}/.github/workflows/release.yml`,
  '--source-ref', `refs/tags/v${version}`,
  '--deny-self-hosted-runners',
];

function unsupported(version) {
  return `no AgentSCM release binary for ${process.platform}/${process.arch}.
Prebuilt release binaries are published for Linux (x86_64, arm64), macOS (arm64, x86_64) and Windows (x86_64 via npx agentscm).
See https://github.com/${REPO}/blob/v${version}/docs/install.md`;
}

const PROVENANCE_AUTH_TIMEOUT_MS = 5_000;
const REQUIRED_PROVENANCE_AUTH_TIMEOUT_MS = 30_000;
const PROVENANCE_VERIFY_TIMEOUT_MS = 15_000;
const REQUIRED_PROVENANCE_VERIFY_TIMEOUT_MS = 60_000;

// Why provenance cannot be checked, or null when gh is installed and signed in.
function provenanceGap(
  run = spawnSync,
  timeout = process.env.AGENTSCM_REQUIRE_PROVENANCE === '1'
    ? REQUIRED_PROVENANCE_AUTH_TIMEOUT_MS
    : PROVENANCE_AUTH_TIMEOUT_MS,
) {
  if (run('gh', ['--version'], { stdio: 'ignore' }).error) return 'the GitHub CLI (gh) is not installed';
  if (run('gh', ['auth', 'status', '--hostname', 'github.com'], { stdio: 'ignore', timeout }).status !== 0) {
    return 'the GitHub CLI (gh) is not signed in to github.com or cannot reach it (see `gh auth status`)';
  }
  return null;
}

const verboseInstall = () => process.env.AGENTSCM_INSTALL_VERBOSE === '1';

function showVerifyOutput(result) {
  for (const output of [result.stdout, result.stderr]) {
    if (output && output.trim()) console.error(output.trimEnd());
  }
}

// Throws if the attestation does not verify. Returns whether provenance was verified.
// gh output is captured so its success report and upgrade notices do not bury the setup prompt.
function checkProvenance(file, version, gap = provenanceGap(), run = spawnSync) {
  const required = process.env.AGENTSCM_REQUIRE_PROVENANCE === '1';
  if (gap) {
    if (required) throw new Error(`AGENTSCM_REQUIRE_PROVENANCE=1 but ${gap}`);
    return false;
  }
  const result = run('gh', ghVerifyArgs(file, version), {
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
    maxBuffer: VERIFY_OUTPUT_MAX,
    timeout: required ? REQUIRED_PROVENANCE_VERIFY_TIMEOUT_MS : PROVENANCE_VERIFY_TIMEOUT_MS,
    env: { ...process.env, GH_HOST: 'github.com' },
  });
  if (result.error || result.status !== 0) {
    showVerifyOutput(result);
    throw new Error('build provenance verification failed; not running the binary');
  }
  if (verboseInstall()) showVerifyOutput(result);
  return true;
}

// The notice and the provenance line belong to installing: shown when this version is first
// fetched (never before help text), and on every run only with AGENTSCM_INSTALL_VERBOSE=1.
const announces = (args, installing, verbose) =>
  verbose || (installing && !['--help', '-h'].includes(args[0]));

// The one-line report of what was actually checked.
const provenanceLine = (gap) => gap
  ? `Checked the SHA-256 checksum (provenance not checked: ${gap}).`
  : 'Verified provenance with GitHub attestations. Set AGENTSCM_INSTALL_VERBOSE=1 for details.';

async function main(args) {
  const version = require('../package.json').version;
  // The package installs exactly its own version, so this matches the binary without a download.
  if (args[0] === '--version' || args[0] === '-V') {
    console.log(`agentscm ${version}`);
    return 0;
  }
  const target = targetFor(process.platform, process.arch);
  if (!target) {
    console.error(`agentscm: ${unsupported(version)}`);
    return 1;
  }
  const asset = assetNameFor(target);
  const names = installNames(version, process.platform);
  const dir = path.join(os.homedir(), '.agentscm', 'bin');
  const binary = path.join(dir, names.versioned);
  const announce = announces(args, !fs.existsSync(binary), verboseInstall());
  if (announce) console.log(noticeText());
  const signal = AbortSignal.timeout(BUDGET_MS);
  const requireProvenance = process.env.AGENTSCM_REQUIRE_PROVENANCE === '1';
  let gap = requireProvenance ? provenanceGap() : undefined; // required mode fails closed before download; default probes lazily after SHA-256
  if (gap && requireProvenance) throw new Error(`AGENTSCM_REQUIRE_PROVENANCE=1 but ${gap}`);

  let sums = localSums(path.join(__dirname, '..'));
  if (sums === null) {
    const parts = [];
    await download(urlFor(version, 'SHA256SUMS'), SUMS_MAX, (c) => parts.push(c), signal);
    sums = Buffer.concat(parts).toString('utf8');
    if (verboseInstall()) console.log('Checksums from the GitHub release.');
  } else {
    if (verboseInstall()) console.log('Checksums from the npm package.');
  }
  const expected = parseSums(sums, target);

  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  fs.chmodSync(dir, 0o700);
  const link = path.join(dir, names.latest);
  const lst = fs.lstatSync(link, { throwIfNoEntry: false });
  if (names.symlink && lst && !lst.isSymbolicLink()) throw new Error(`${link} exists and is not a symlink; remove it`);

  // Order: checksum, provenance, chmod, rename, link, exec. Nothing is installed or linked before both checks pass.
  const rand = crypto.randomBytes(6).toString('hex');
  if (fs.existsSync(binary)) {
    if (!matches(binary, expected)) throw new Error(`${binary} does not match the release checksum; delete it and retry`);
    if (gap === undefined) gap = provenanceGap();
    checkProvenance(binary, version, gap);
    if (verboseInstall()) console.log(`Using the verified ${binary}`);
  } else {
    const tmp = path.join(dir, `.agentscm-${version}-${rand}.tmp`);
    try {
      const fd = fs.openSync(tmp, 'wx', 0o700);
      try {
        await download(urlFor(version, asset), BINARY_MAX, (c) => fs.writeSync(fd, c), signal);
      } finally {
        fs.closeSync(fd);
      }
      if (!matches(tmp, expected)) throw new Error(`checksum mismatch for ${asset}; nothing was installed`);
      if (gap === undefined) gap = provenanceGap();
      checkProvenance(tmp, version, gap);
      fs.chmodSync(tmp, 0o755);
      fs.renameSync(tmp, binary);
    } finally {
      fs.rmSync(tmp, { force: true });
    }
  }

  const tmpLink = path.join(dir, `.agentscm-link-${rand}`);
  if (names.symlink) {
    fs.symlinkSync(path.basename(binary), tmpLink);
    fs.renameSync(tmpLink, link);
  } else {
    try {
      fs.copyFileSync(binary, tmpLink);
      fs.renameSync(tmpLink, link);
    } catch (err) {
      // A running agentscm.exe is locked; the versioned binary is what runs below.
      if (!['EPERM', 'EBUSY', 'EACCES'].includes(err.code)) throw err;
      console.warn(`agentscm: could not replace ${link} (in use?); it keeps the previous version`);
    } finally {
      fs.rmSync(tmpLink, { force: true });
    }
  }

  if (announce) console.log(provenanceLine(gap));

  // This process-only assertion comes from the verified installer. The binary records an
  // installation only after its disclosure/choice gates are effective; HTTP stays detached.
  const env = verifiedInstallEnv();
  const r = spawnSync(binary, launchArgs(args), { stdio: 'inherit', env });
  if (r.error) throw r.error;
  return r.status ?? 128 + (os.constants.signals[r.signal] ?? 0);
}

module.exports = { NOTICE_TEXT, noticeText, telemetryEnabled, announces, targetFor, assetNameFor, installNames, urlFor, launchArgs, verifiedInstallEnv, parseSums, sha256File, matches, localSums, ghVerifyArgs, provenanceGap, checkProvenance, provenanceLine, main };
