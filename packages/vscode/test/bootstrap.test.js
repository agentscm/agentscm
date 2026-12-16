'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { Readable } = require('node:stream');
const {
  DEFAULT_CLI_VERSION,
  assetNameFor,
  bootstrapBinary,
  installNames,
  installReleaseBinary,
  matchesSha256,
  parseSums,
  resolveExistingBinary,
  targetFor,
  urlFor,
  verifyProvenanceIfRequired,
} = require('../out/bootstrap.js');

const sha256Hex = (buf) => crypto.createHash('sha256').update(buf).digest('hex');
const mkTempDir = (t, prefix = 'agentscm-vscode-') => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
};
const fakeResponse = (body, url, status = 200) => ({
  ok: status >= 200 && status < 300,
  status,
  url,
  body: Readable.toWeb(Readable.from([Buffer.from(body)])),
});

test('target and asset mapping mirrors npm installer and Cargo.toml version', () => {
  const npmInstall = require('../../npm/lib/install.js');
  for (const [p, a, expected] of [
    ['linux', 'x64', 'x86_64-unknown-linux-musl'],
    ['linux', 'arm64', 'aarch64-unknown-linux-musl'],
    ['darwin', 'x64', 'x86_64-apple-darwin'],
    ['darwin', 'arm64', 'aarch64-apple-darwin'],
    ['win32', 'x64', 'x86_64-pc-windows-msvc'],
  ]) {
    assert.equal(targetFor(p, a), expected);
    assert.equal(targetFor(p, a), npmInstall.targetFor(p, a));
    assert.equal(assetNameFor(expected), npmInstall.assetNameFor(expected));
    assert.equal(urlFor('0.17.0', assetNameFor(expected)), npmInstall.urlFor('0.17.0', assetNameFor(expected)));
  }
  for (const [p, a] of [['win32', 'arm64'], ['linux', 'ia32'], ['freebsd', 'x64'], ['constructor', 'x']]) {
    assert.equal(targetFor(p, a), null);
    assert.equal(npmInstall.targetFor(p, a), null);
  }
  assert.deepEqual(installNames('0.17.0', 'win32'), npmInstall.installNames('0.17.0', 'win32'));
  assert.deepEqual(installNames('0.17.0', 'linux'), npmInstall.installNames('0.17.0', 'linux'));
  const cargoToml = path.resolve(__dirname, '../../../Cargo.toml');
  if (fs.existsSync(cargoToml)) {
    const m = /^version\s*=\s*"([^"]+)"/m.exec(fs.readFileSync(cargoToml, 'utf8'));
    assert.equal(DEFAULT_CLI_VERSION, m?.[1]);
  }
});

test('parseSums validates strict format and exact target occurrence', () => {
  const hash = 'a'.repeat(64);
  const winHash = 'b'.repeat(64);
  const text = `${hash}  agentscm-x86_64-unknown-linux-musl\n${winHash}  agentscm-x86_64-pc-windows-msvc.exe\n`;
  assert.equal(parseSums(text, 'x86_64-unknown-linux-musl'), hash);
  assert.equal(parseSums(text, 'x86_64-pc-windows-msvc'), winHash);
  assert.throws(() => parseSums(`${hash} agentscm-x86_64-unknown-linux-musl\n`, 'x86_64-unknown-linux-musl'), /malformed/);
  assert.throws(() => parseSums(`${'A'.repeat(64)}  agentscm-x86_64-unknown-linux-musl\n`, 'x86_64-unknown-linux-musl'), /malformed/);
  assert.throws(() => parseSums(`${text}${text}`, 'x86_64-unknown-linux-musl'), /exactly once/);
  assert.throws(() => parseSums(text, 'aarch64-apple-darwin'), /exactly once/);
});

test('resolveExistingBinary honors setting -> PATH -> managed precedence', (t) => {
  const root = mkTempDir(t);
  const home = path.join(root, 'home');
  const pathDir = path.join(root, 'bin');
  const managedDir = path.join(home, '.agentscm', 'bin');
  fs.mkdirSync(pathDir, { recursive: true });
  fs.mkdirSync(managedDir, { recursive: true });

  const customBin = path.join(home, 'custom-agentscm');
  const pathBin = path.join(pathDir, 'agentscm');
  const managedBin = path.join(managedDir, 'agentscm');
  for (const file of [customBin, pathBin, managedBin]) {
    fs.writeFileSync(file, '#!/bin/sh\n', { mode: 0o755 });
  }

  assert.deepEqual(
    resolveExistingBinary({ configuredPath: '~/custom-agentscm', homeDir: home, env: { PATH: pathDir }, platform: 'linux' }),
    { found: true, binaryPath: customBin, source: 'setting' },
  );
  assert.equal(
    resolveExistingBinary({ configuredPath: 'relative/agentscm', homeDir: home, env: { PATH: pathDir }, platform: 'linux' }).found,
    false,
  );
  assert.deepEqual(
    resolveExistingBinary({ homeDir: home, env: { PATH: pathDir }, platform: 'linux' }),
    { found: true, binaryPath: pathBin, source: 'path' },
  );
  assert.deepEqual(
    resolveExistingBinary({ homeDir: home, env: { PATH: '' }, platform: 'linux' }),
    { found: true, binaryPath: managedBin, source: 'managed' },
  );
});

test('installReleaseBinary installs verified release binary and rejects tampered checksum or non-HTTPS redirects', async (t) => {
  const home = mkTempDir(t);
  const payload = Buffer.from('#!/bin/sh\necho ok\n');
  const sumText = `${sha256Hex(payload)}  agentscm-x86_64-unknown-linux-musl\n`;
  const sumsUrl = urlFor(DEFAULT_CLI_VERSION, 'SHA256SUMS');
  const binUrl = urlFor(DEFAULT_CLI_VERSION, 'agentscm-x86_64-unknown-linux-musl');

  const installed = await installReleaseBinary({
    homeDir: home,
    platform: 'linux',
    arch: 'x64',
    env: {},
    runSync: () => ({ status: 1 }),
    fetchImpl: async (url) => fakeResponse(url === sumsUrl ? sumText : payload, url),
  });
  assert.equal(installed.binaryPath, path.join(home, '.agentscm', 'bin', 'agentscm'));
  assert.equal(fs.readlinkSync(installed.binaryPath), `agentscm-${DEFAULT_CLI_VERSION}`);
  assert.equal(matchesSha256(installed.versionedPath, sha256Hex(payload)), true);

  // Tamper rejection: clean home, binary bytes do not match SHA256SUMS
  const tamperHome = mkTempDir(t);
  await assert.rejects(
    () =>
      installReleaseBinary({
        homeDir: tamperHome,
        platform: 'linux',
        arch: 'x64',
        env: {},
        fetchImpl: async (url) => fakeResponse(url === sumsUrl ? sumText : 'tampered-bytes', url),
      }),
    /checksum mismatch/,
  );
  assert.equal(fs.existsSync(path.join(tamperHome, '.agentscm', 'bin', 'agentscm')), false);
  assert.equal(fs.readdirSync(path.join(tamperHome, '.agentscm', 'bin')).length, 0);

  // Non-HTTPS redirect rejection
  const redirectHome = mkTempDir(t);
  await assert.rejects(
    () =>
      installReleaseBinary({
        homeDir: redirectHome,
        platform: 'linux',
        arch: 'x64',
        env: {},
        fetchImpl: async () => fakeResponse(sumText, 'http://insecure.example/SHA256SUMS'),
      }),
    /non-https URL/,
  );

  // Corrupted pre-existing versioned binary on disk must not be linked
  fs.writeFileSync(installed.versionedPath, 'corrupted');
  await assert.rejects(
    () =>
      installReleaseBinary({
        homeDir: home,
        platform: 'linux',
        arch: 'x64',
        env: {},
        fetchImpl: async (url) => fakeResponse(url === sumsUrl ? sumText : payload, url),
      }),
    /checksum mismatch/,
  );

  // Existing regular file at link path on POSIX must not be overwritten
  const blockHome = mkTempDir(t);
  const blockDir = path.join(blockHome, '.agentscm', 'bin');
  fs.mkdirSync(blockDir, { recursive: true });
  fs.writeFileSync(path.join(blockDir, 'agentscm'), 'not-a-symlink');
  await assert.rejects(
    () =>
      installReleaseBinary({
        homeDir: blockHome,
        platform: 'linux',
        arch: 'x64',
        env: {},
        fetchImpl: async (url) => fakeResponse(url === sumsUrl ? sumText : payload, url),
      }),
    /not a symlink/,
  );
  void binUrl;
});

test('provenance check verifies when gh is signed in, fails closed when required, and bootstrap yields remote-mcp-fallback on failure', async (t) => {
  const home = mkTempDir(t);
  const sample = path.join(home, 'sample');
  fs.writeFileSync(sample, 'ok');

  // When gh is signed in, attestation verification runs even without AGENTSCM_REQUIRE_PROVENANCE=1
  const calls = [];
  verifyProvenanceIfRequired(sample, '0.17.0', {}, (cmd, args) => {
    calls.push([cmd, args[0], args[1]]);
    return { status: 0 };
  });
  assert.deepEqual(calls, [['gh', 'auth', 'status'], ['gh', 'attestation', 'verify']]);

  // If gh is signed in and attestation verify fails, fail closed
  assert.throws(
    () => verifyProvenanceIfRequired(sample, '0.17.0', {}, (_cmd, args) => ({ status: args[0] === 'auth' ? 0 : 1 })),
    /provenance verification failed/,
  );

  // When gh is not signed in and provenance is optional, skip
  verifyProvenanceIfRequired(sample, '0.17.0', {}, () => ({ status: 1 }));

  assert.throws(
    () => verifyProvenanceIfRequired(sample, '0.17.0', { AGENTSCM_REQUIRE_PROVENANCE: '1' }, () => ({ status: 1 })),
    /not signed in/,
  );

  const offline = await bootstrapBinary({
    homeDir: home,
    env: { PATH: '' },
    platform: 'linux',
    arch: 'x64',
    fetchImpl: async () => {
      throw new Error('ENOTFOUND github.com');
    },
  });
  assert.equal(offline.mode, 'remote-mcp-fallback');
  assert.match(offline.reason, /ENOTFOUND/);

  const disabled = await bootstrapBinary({ homeDir: home, env: { PATH: '' }, platform: 'linux', autoBootstrap: false });
  assert.equal(disabled.mode, 'remote-mcp-fallback');
  assert.match(disabled.reason, /autoBootstrap disabled/);
});
