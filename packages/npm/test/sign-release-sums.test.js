'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const scriptPath = path.resolve(__dirname, '../../../.github/sign-release-sums.js');

function generateSigningMaterial() {
  const { publicKey, privateKey } = crypto.generateKeyPairSync('ed25519');
  const spki = publicKey.export({ type: 'spki', format: 'der' });
  const pubHex = spki.subarray(-32).toString('hex');
  const pem = privateKey.export({ type: 'pkcs8', format: 'pem' });
  return { publicKey, pubHex, pem };
}

function runSign(cwd, args, env) {
  return spawnSync(process.execPath, [scriptPath, ...args], {
    cwd,
    encoding: 'utf8',
    env: { PATH: process.env.PATH, ...env },
  });
}

test('sign-release-sums signs SHA256SUMS against RELEASE.json and produces a verifiable Ed25519 signature', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-sign-sums-json-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const { publicKey, pubHex, pem } = generateSigningMaterial();
  const sumsContent = `${'2e'.repeat(32)}  agentscm-aarch64-apple-darwin\n`;
  const sumsPath = path.join(root, 'SHA256SUMS');
  const sigPath = path.join(root, 'SHA256SUMS.sig');
  const releaseJsonPath = path.join(root, 'RELEASE.json');
  fs.writeFileSync(sumsPath, sumsContent);
  fs.writeFileSync(
    releaseJsonPath,
    JSON.stringify({
      version: '0.20.0',
      source_commit: 'a'.repeat(40),
      release_public_key_hex: pubHex,
    }),
  );

  const res = runSign(
    root,
    ['--sums', sumsPath, '--out', sigPath, '--pub-source', releaseJsonPath],
    { VERSION: '0.20.0', RELEASE_SIGNING_KEY: pem },
  );
  assert.equal(res.status, 0, res.stderr);

  const sigHex = fs.readFileSync(sigPath, 'utf8');
  assert.match(sigHex, /^[0-9a-f]{128}\n$/);
  const sigBytes = Buffer.from(sigHex.trim(), 'hex');
  assert.equal(sigBytes.length, 64);

  const expectedPayload = Buffer.from(`agentscm.release-sha256sums/v1\nv0.20.0\n${sumsContent}`, 'utf8');
  assert.equal(crypto.verify(null, expectedPayload, publicKey, sigBytes), true);

  const wrongVersionPayload = Buffer.from(`agentscm.release-sha256sums/v1\nv0.20.1\n${sumsContent}`, 'utf8');
  assert.equal(crypto.verify(null, wrongVersionPayload, publicKey, sigBytes), false);

  const tamperedSumsPayload = Buffer.from(
    `agentscm.release-sha256sums/v1\nv0.20.0\n${'ff'.repeat(32)}  agentscm-aarch64-apple-darwin\n`,
    'utf8',
  );
  assert.equal(crypto.verify(null, tamperedSumsPayload, publicKey, sigBytes), false);
});

test('sign-release-sums fails closed when RELEASE.json release_public_key_hex does not match RELEASE_SIGNING_KEY', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-sign-sums-mismatch-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const keyA = generateSigningMaterial();
  const keyB = generateSigningMaterial();
  const sumsPath = path.join(root, 'SHA256SUMS');
  const sigPath = path.join(root, 'SHA256SUMS.sig');
  const releaseJsonPath = path.join(root, 'RELEASE.json');
  fs.writeFileSync(sumsPath, `${'ab'.repeat(32)}  agentscm-x86_64-unknown-linux-musl\n`);
  fs.writeFileSync(releaseJsonPath, JSON.stringify({ release_public_key_hex: keyB.pubHex }));

  const res = runSign(
    root,
    ['--sums', sumsPath, '--out', sigPath, '--pub-source', releaseJsonPath],
    { VERSION: '0.20.0', RELEASE_SIGNING_KEY: keyA.pem },
  );
  assert.notEqual(res.status, 0);
  assert.equal(fs.existsSync(sigPath), false);
  assert.match(res.stderr, /does not match compiled-in/);
});

test('sign-release-sums rejects malformed JSON or invalid release_public_key_hex in .json pub-source', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-sign-sums-bad-json-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const { pubHex, pem } = generateSigningMaterial();
  const sumsPath = path.join(root, 'SHA256SUMS');
  const sigPath = path.join(root, 'SHA256SUMS.sig');
  const releaseJsonPath = path.join(root, 'RELEASE.json');
  fs.writeFileSync(sumsPath, `${'ab'.repeat(32)}  agentscm-x86_64-unknown-linux-musl\n`);

  for (const [label, body, expectedErr] of [
    ['malformed JSON', '{not-valid-json', /invalid JSON/],
    ['missing key field', JSON.stringify({ version: '0.20.0' }), /release_public_key_hex/],
    ['uppercase hex', JSON.stringify({ release_public_key_hex: pubHex.toUpperCase() }), /release_public_key_hex/],
    ['truncated hex', JSON.stringify({ release_public_key_hex: pubHex.slice(0, 62) }), /release_public_key_hex/],
  ]) {
    fs.writeFileSync(releaseJsonPath, body);
    const res = runSign(
      root,
      ['--sums', sumsPath, '--out', sigPath, '--pub-source', releaseJsonPath],
      { VERSION: '0.20.0', RELEASE_SIGNING_KEY: pem },
    );
    assert.notEqual(res.status, 0, label);
    assert.equal(fs.existsSync(sigPath), false, label);
    assert.match(res.stderr, expectedErr, label);
  }
});

test('sign-release-sums continues supporting Rust client_update.rs --pub-source', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-sign-sums-rs-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const { publicKey, pubHex, pem } = generateSigningMaterial();
  const sumsContent = `${'cd'.repeat(32)}  agentscm-x86_64-pc-windows-msvc.exe\n`;
  const sumsPath = path.join(root, 'SHA256SUMS');
  const sigPath = path.join(root, 'SHA256SUMS.sig');
  const rsPath = path.join(root, 'client_update.rs');
  fs.writeFileSync(sumsPath, sumsContent);
  fs.writeFileSync(rsPath, `pub(crate) const RELEASE_PUBLIC_KEY_HEX: &str =\n    "${pubHex}";\n`);

  const res = runSign(
    root,
    ['--sums', sumsPath, '--out', sigPath, '--pub-source', rsPath],
    { VERSION: '0.20.0-rc.1', RELEASE_SIGNING_KEY: pem },
  );
  assert.equal(res.status, 0, res.stderr);

  const sigBytes = Buffer.from(fs.readFileSync(sigPath, 'utf8').trim(), 'hex');
  const expectedPayload = Buffer.from(`agentscm.release-sha256sums/v1\nv0.20.0-rc.1\n${sumsContent}`, 'utf8');
  assert.equal(crypto.verify(null, expectedPayload, publicKey, sigBytes), true);
});
