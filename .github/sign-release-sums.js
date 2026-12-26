'use strict';
// Sign dist/SHA256SUMS with the Ed25519 release signing key and verify against RELEASE.json or client_update.rs.
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');

const DOMAIN = 'agentscm.release-sha256sums/v1\n';
const ED25519_SPKI_PREFIX = '302a300506032b6570032100';
const MAX_SUMS_BYTES = 64 * 1024;
const VERSION_RE = /^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?$/;
const PUB_KEY_HEX_RE = /^[0-9a-f]{64}$/;
const PUB_KEY_RE = /pub\(crate\) const RELEASE_PUBLIC_KEY_HEX:\s*&str\s*=\s*"([0-9a-f]{64})";/;

function parseArgs(argv) {
  let sums = path.join('dist', 'SHA256SUMS');
  let out = path.join('dist', 'SHA256SUMS.sig');
  let pubSource = path.join('src', 'client_update.rs');
  for (let i = 0; i < argv.length; i += 1) {
    const flag = argv[i];
    const value = argv[i + 1];
    if (!value) {
      throw new Error(`missing value for ${flag}`);
    }
    if (flag === '--sums') {
      sums = value;
    } else if (flag === '--out') {
      out = value;
    } else if (flag === '--pub-source') {
      pubSource = value;
    } else {
      throw new Error(`unknown option: ${flag}`);
    }
    i += 1;
  }
  return { sums, out, pubSource };
}

function extractExpectedPubHex(pubSource, sourceText) {
  if (pubSource.endsWith('.json')) {
    let parsed;
    try {
      parsed = JSON.parse(sourceText);
    } catch (err) {
      throw new Error(`invalid JSON in ${pubSource}: ${err.message}`);
    }
    const hex = parsed && typeof parsed === 'object' ? parsed.release_public_key_hex : undefined;
    if (typeof hex !== 'string' || !PUB_KEY_HEX_RE.test(hex)) {
      throw new Error(`release_public_key_hex (64 lowercase hex chars) not found in ${pubSource}`);
    }
    return hex;
  }
  const match = PUB_KEY_RE.exec(sourceText);
  if (!match) {
    throw new Error(`RELEASE_PUBLIC_KEY_HEX constant not found in ${pubSource}`);
  }
  return match[1];
}

function main() {
  const { sums, out, pubSource } = parseArgs(process.argv.slice(2));
  const version = (process.env.VERSION || '').trim();
  if (!VERSION_RE.test(version)) {
    throw new Error(`invalid VERSION: ${JSON.stringify(version)}`);
  }
  const pem = process.env.RELEASE_SIGNING_KEY || '';
  if (!pem.trim()) {
    throw new Error('RELEASE_SIGNING_KEY is required');
  }
  const sourceText = fs.readFileSync(pubSource, 'utf8');
  const expectedPubHex = extractExpectedPubHex(pubSource, sourceText);

  const privateKey = crypto.createPrivateKey({ key: pem, format: 'pem' });
  if (privateKey.asymmetricKeyType !== 'ed25519') {
    throw new Error(`unexpected key type: ${privateKey.asymmetricKeyType}`);
  }
  const publicKey = crypto.createPublicKey(privateKey);
  const spki = publicKey.export({ type: 'spki', format: 'der' });
  const spkiHex = spki.toString('hex');
  if (!spkiHex.startsWith(ED25519_SPKI_PREFIX) || spki.length !== 44) {
    throw new Error('unexpected Ed25519 SPKI structure');
  }
  const derivedPubHex = spki.subarray(12).toString('hex');
  if (derivedPubHex !== expectedPubHex) {
    throw new Error(
      `RELEASE_SIGNING_KEY public key ${derivedPubHex} does not match compiled-in ${expectedPubHex}`,
    );
  }

  const sumsBytes = fs.readFileSync(sums);
  if (sumsBytes.length === 0 || sumsBytes.length > MAX_SUMS_BYTES) {
    throw new Error(`${sums} size ${sumsBytes.length} outside 1..=${MAX_SUMS_BYTES}`);
  }
  const payload = Buffer.concat([Buffer.from(`${DOMAIN}v${version}\n`, 'utf8'), sumsBytes]);
  const sig = crypto.sign(null, payload, privateKey);
  if (sig.length !== 64 || !crypto.verify(null, payload, publicKey, sig)) {
    throw new Error('Ed25519 self-verification failed');
  }
  fs.writeFileSync(out, `${sig.toString('hex')}\n`, 'utf8');
}

main();
