'use strict';
// Runs install.sh against a stub curl that serves only the fixture SHA256SUMS, so no network is used.
const test = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const installSh = path.join(__dirname, '..', '..', '..', 'install.sh');
const fixtureSums = path.join(__dirname, 'fixtures', 'SHA256SUMS');
const target = { 'linux/x64': 'x86_64-unknown-linux-musl', 'darwin/arm64': 'aarch64-apple-darwin' }[`${process.platform}/${process.arch}`]; // both are in the fixture
const skip = !target && 'install.sh needs Linux x86_64 or macOS arm64 here';

function run(sums, extraEnv = {}, stubs = {}, script = installSh, args = []) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-sh-'));
  try {
    const bin = path.join(dir, 'bin');
    fs.mkdirSync(bin);
    fs.writeFileSync(path.join(dir, 'SHA256SUMS'), sums);
    const curl = `#!/bin/sh
for a; do [ "$prev" = -o ] && out=$a; prev=$a; url=$a; done
case "$url" in */SHA256SUMS) cp "$SUMS" "$out" ;; *) exit 22 ;; esac
`;
    for (const [name, body] of Object.entries({ curl, ...stubs })) fs.writeFileSync(path.join(bin, name), body, { mode: 0o755 });
    const env = { PATH: `${bin}:${process.env.PATH}`, HOME: dir, SUMS: path.join(dir, 'SHA256SUMS'), AGENTSCM_VERSION: '0.0.0-test', ...extraEnv };
    for (const [k, v] of Object.entries(env)) {
      if (v === undefined) delete env[k];
    }
    return spawnSync('sh', [script, ...args], { encoding: 'utf8', env });
  } finally {
    fs.rmSync(dir, { recursive: true });
  }
}

test('install.sh accepts a SHA256SUMS that lists the Windows .exe', { skip }, () => {
  const r = run(fs.readFileSync(fixtureSums, 'utf8'));
  assert.match(r.stderr, new RegExp(`could not download agentscm-${target}`)); // got past the checksum file checks
  assert.doesNotMatch(r.stderr, /malformed/);
});

test('install.sh rejects a malformed SHA256SUMS line', { skip }, () => {
  const r = run(`${fs.readFileSync(fixtureSums, 'utf8')}junk\n`);
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /SHA256SUMS has a malformed line/);
});

test('install.sh dies under AGENTSCM_REQUIRE_PROVENANCE=1 when gh is not signed in', { skip }, () => {
  const r = run(fs.readFileSync(fixtureSums, 'utf8'), { AGENTSCM_REQUIRE_PROVENANCE: '1' }, { gh: '#!/bin/sh\n[ "$1" = auth ] && exit 1\nexit 0\n' });
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /AGENTSCM_REQUIRE_PROVENANCE=1 but the GitHub CLI \(gh\) is not signed in/);
});

test('install.sh hides successful gh details and offers verbose diagnostics', { skip }, () => {
  const binary = '#!/bin/sh\nexit 0\n';
  const hash = crypto.createHash('sha256').update(binary).digest('hex');
  const validSums = `${hash}  agentscm-${target}\n`;
  const curl = `#!/bin/sh
for a; do [ "$prev" = -o ] && out=$a; prev=$a; url=$a; done
case "$url" in */SHA256SUMS) cp "$SUMS" "$out" ;; *) printf '#!/bin/sh\\nexit 0\\n' >"$out" ;; esac
`;
  const gh = '#!/bin/sh\nif [ "$1" = auth ]; then [ "$2" = status ] && [ "$3" = --hostname ] && [ "$4" = github.com ]; exit $?; fi\n[ "$GH_HOST" = github.com ] || exit 1\necho "verified attestation"\necho "upgrade gh now" >&2\n';

  const quiet = run(validSums, { GH_HOST: 'untrusted.invalid' }, { curl, gh });
  assert.equal(quiet.status, 0, quiet.stderr);
  assert.match(quiet.stdout, /Verified provenance with GitHub attestations\. Set AGENTSCM_INSTALL_VERBOSE=1 for details\./);
  assert.doesNotMatch(`${quiet.stdout}${quiet.stderr}`, /verified attestation|upgrade gh now/);

  const verbose = run(validSums, { AGENTSCM_INSTALL_VERBOSE: '1' }, { curl, gh });
  assert.equal(verbose.status, 0, verbose.stderr);
  assert.match(verbose.stderr, /verified attestation/);
  assert.match(verbose.stderr, /upgrade gh now/);
});

test('install.sh exposes gh diagnostics when provenance verification fails', { skip }, () => {
  const binary = '#!/bin/sh\nexit 0\n';
  const hash = crypto.createHash('sha256').update(binary).digest('hex');
  const validSums = `${hash}  agentscm-${target}\n`;
  const curl = `#!/bin/sh
for a; do [ "$prev" = -o ] && out=$a; prev=$a; url=$a; done
case "$url" in */SHA256SUMS) cp "$SUMS" "$out" ;; *) printf '#!/bin/sh\\nexit 0\\n' >"$out" ;; esac
`;
  const gh = '#!/bin/sh\n[ "$1" = auth ] && exit 0\necho "attestation mismatch" >&2\nexit 1\n';
  const failed = run(validSums, {}, { curl, gh });
  assert.notEqual(failed.status, 0);
  assert.match(failed.stderr, /attestation mismatch/);
  assert.match(failed.stderr, /build provenance verification failed; not running the binary/);
});

test('install.sh says only the checksum was checked when gh is signed out', { skip }, () => {
  const binary = '#!/bin/sh\nexit 0\n';
  const sums = `${crypto.createHash('sha256').update(binary).digest('hex')}  agentscm-${target}\n`;
  const curl = `#!/bin/sh
for a; do [ "$prev" = -o ] && out=$a; prev=$a; url=$a; done
case "$url" in */SHA256SUMS) cp "$SUMS" "$out" ;; *) printf '#!/bin/sh\\nexit 0\\n' >"$out" ;; esac
`;
  const r = run(sums, {}, { curl, gh: '#!/bin/sh\n[ "$1" = auth ] && exit 1\nexit 0\n' });
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stdout, /^Checked the SHA-256 checksum from the release \(provenance not checked: the GitHub CLI \(gh\) is not signed in.*\)\.$/m);
  assert.doesNotMatch(r.stdout, /Verified/);
});

test('unpinned install.sh resolves latest stable vX.Y.Z from /releases/latest redirect', { skip }, (t) => {
  const binary = '#!/bin/sh\necho "launched:$AGENTSCM_VERIFIED_INSTALL:$*"\n';
  const sums = `${crypto.createHash('sha256').update(binary).digest('hex')}  agentscm-${target}\n`;
  const logDir = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-sh-log-'));
  t.after(() => fs.rmSync(logDir, { recursive: true, force: true }));
  const urlsLog = path.join(logDir, 'urls.log');
  const curl = `#!/bin/sh
for a; do [ "$prev" = -o ] && out=$a; prev=$a; url=$a; done
echo "$url" >> "$URLS_LOG"
case "$url" in
  https://github.com/agentscm/agentscm/releases/latest)
    printf 'https://github.com/agentscm/agentscm/releases/tag/v1.2.3'
    ;;
  https://github.com/agentscm/agentscm/releases/download/v1.2.3/SHA256SUMS)
    cp "$SUMS" "$out"
    ;;
  https://github.com/agentscm/agentscm/releases/download/v1.2.3/agentscm-${target})
    printf '%s' "$TEST_BIN" >"$out"
    ;;
  *)
    exit 22
    ;;
esac
`;
  for (const agentVersion of [undefined, '']) {
    fs.writeFileSync(urlsLog, '');
    const r = run(sums, { AGENTSCM_VERSION: agentVersion, URLS_LOG: urlsLog, TEST_BIN: binary }, {
      curl,
      gh: '#!/bin/sh\n[ "$1" = auth ] && exit 1\nexit 0\n',
    });
    assert.equal(r.status, 0, r.stderr);
    assert.match(r.stdout, /^launched:1:quickstart$/m);
    assert.deepEqual(fs.readFileSync(urlsLog, 'utf8').trim().split('\n'), [
      'https://github.com/agentscm/agentscm/releases/latest',
      'https://github.com/agentscm/agentscm/releases/download/v1.2.3/SHA256SUMS',
      `https://github.com/agentscm/agentscm/releases/download/v1.2.3/agentscm-${target}`,
    ]);
  }
});

test('unpinned install.sh rejects untrusted redirect hosts, prereleases, and malformed tags', { skip }, (t) => {
  const logDir = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-sh-bad-'));
  t.after(() => fs.rmSync(logDir, { recursive: true, force: true }));
  const urlsLog = path.join(logDir, 'urls.log');
  const curl = `#!/bin/sh
for a; do prev=$a; url=$a; done
echo "$url" >> "$URLS_LOG"
printf '%s' "$MOCK_REDIRECT_URL"
`;
  for (const badUrl of [
    'https://evil.example/agentscm/agentscm/releases/tag/v1.2.3',
    'https://github.com/other/agentscm/releases/tag/v1.2.3',
    'http://github.com/agentscm/agentscm/releases/tag/v1.2.3',
    'https://github.com/agentscm/agentscm/releases/tag/v1.2.3-alpha.1',
    'https://github.com/agentscm/agentscm/releases/tag/v1.2.3+build.1',
    'https://github.com/agentscm/agentscm/releases/tag/v01.2.3',
    'https://github.com/agentscm/agentscm/releases/tag/v1.2',
    'https://github.com/agentscm/agentscm/releases/tag/v1.2.3.4',
    'https://github.com/agentscm/agentscm/releases/tag/v1.2.3/extra',
    'https://github.com/agentscm/agentscm/releases/tag/v1.2.3/../v9.9.9',
    'https://github.com/agentscm/agentscm/releases/tag/v1.2.3?next=1',
    'https://github.com/agentscm/agentscm/releases',
  ]) {
    fs.writeFileSync(urlsLog, '');
    const r = run(fs.readFileSync(fixtureSums, 'utf8'), { AGENTSCM_VERSION: undefined, MOCK_REDIRECT_URL: badUrl, URLS_LOG: urlsLog }, { curl });
    assert.notEqual(r.status, 0, badUrl);
    assert.match(r.stderr, /latest release (?:redirect did not point to|tag is not a plain stable SemVer)/, badUrl);
    assert.deepEqual(fs.readFileSync(urlsLog, 'utf8').trim().split('\n'), [
      'https://github.com/agentscm/agentscm/releases/latest',
    ]);
  }
});

test('pinned install.sh uses AGENTSCM_DEFAULT_VERSION without /releases/latest lookup and rejects mismatch', { skip }, (t) => {
  const binary = '#!/bin/sh\necho "pinned:$*"\n';
  const sums = `${crypto.createHash('sha256').update(binary).digest('hex')}  agentscm-${target}\n`;
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-sh-pinned-'));
  t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }));
  const pinnedSh = path.join(tmpDir, 'install.sh');
  fs.writeFileSync(pinnedSh, fs.readFileSync(installSh, 'utf8').replace('AGENTSCM_DEFAULT_VERSION=""', 'AGENTSCM_DEFAULT_VERSION="1.2.3"'), { mode: 0o755 });
  const curl = `#!/bin/sh
for a; do [ "$prev" = -o ] && out=$a; prev=$a; url=$a; done
case "$url" in
  */releases/latest) echo "unexpected latest lookup" >&2; exit 99 ;;
  https://github.com/agentscm/agentscm/releases/download/v1.2.3/SHA256SUMS) cp "$SUMS" "$out" ;;
  https://github.com/agentscm/agentscm/releases/download/v1.2.3/agentscm-${target}) printf '%s' "$TEST_BIN" >"$out" ;;
  *) exit 22 ;;
esac
`;
  const ok = run(sums, { AGENTSCM_VERSION: undefined, TEST_BIN: binary }, { curl, gh: '#!/bin/sh\n[ "$1" = auth ] && exit 1\nexit 0\n' }, pinnedSh);
  assert.equal(ok.status, 0, ok.stderr);
  assert.match(ok.stdout, /^pinned:quickstart$/m);

  const mismatch = run(sums, { AGENTSCM_VERSION: '9.9.9' }, { curl }, pinnedSh);
  assert.notEqual(mismatch.status, 0);
  assert.match(mismatch.stderr, /this script is pinned to 1\.2\.3; download install\.sh from the requested release/);
});

test('default install.sh downloads before probing gh auth and bounds a hanging gh auth probe', { skip }, (t) => {
  const binary = '#!/bin/sh\nexit 0\n';
  const sums = `${crypto.createHash('sha256').update(binary).digest('hex')}  agentscm-${target}\n`;
  const logDir = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-sh-order-'));
  t.after(() => fs.rmSync(logDir, { recursive: true, force: true }));
  const eventsLog = path.join(logDir, 'events.log');
  const curl = `#!/bin/sh
for a; do [ "$prev" = -o ] && out=$a; prev=$a; url=$a; done
echo "curl:$url" >> "$EVENTS_LOG"
case "$url" in */SHA256SUMS) cp "$SUMS" "$out" ;; *) printf '#!/bin/sh\\nexit 0\\n' >"$out" ;; esac
`;
  const ghSignedOut = `#!/bin/sh
echo "gh:$1" >> "$EVENTS_LOG"
[ "$1" = auth ] && exit 1
exit 0
`;
  fs.writeFileSync(eventsLog, '');
  const required = run(sums, { AGENTSCM_REQUIRE_PROVENANCE: '1', EVENTS_LOG: eventsLog }, { curl, gh: ghSignedOut });
  assert.notEqual(required.status, 0);
  assert.deepEqual(fs.readFileSync(eventsLog, 'utf8').trim().split('\n'), ['gh:auth']);

  fs.writeFileSync(eventsLog, '');
  const optional = run(sums, { EVENTS_LOG: eventsLog }, { curl, gh: ghSignedOut });
  assert.equal(optional.status, 0, optional.stderr);
  assert.deepEqual(fs.readFileSync(eventsLog, 'utf8').trim().split('\n'), [
    'curl:https://github.com/agentscm/agentscm/releases/download/v0.0.0-test/SHA256SUMS',
    `curl:https://github.com/agentscm/agentscm/releases/download/v0.0.0-test/agentscm-${target}`,
    'gh:auth',
  ]);

  // Simulate both a hanging gh auth status and the POSIX fallback when timeout is unavailable (macOS).
  const ghHang = `#!/bin/sh
if [ "$1" = auth ]; then sleep 30; fi
exit 0
`;
  const noTimeout = '#!/bin/sh\nexit 127\n';
  const t0 = Date.now();
  const bounded = run(sums, { EVENTS_LOG: eventsLog }, { curl, gh: ghHang, timeout: noTimeout });
  const elapsedMs = Date.now() - t0;
  assert.equal(bounded.status, 0, bounded.stderr);
  assert.ok(elapsedMs < 15_000, `expected bounded <15s probe, took ${elapsedMs}ms`);
  assert.match(bounded.stdout, /^Checked the SHA-256 checksum from the release \(provenance not checked: .*\)\.$/m);
});

test('install.sh forwards login subcommands directly and prefixes quickstart only for leading flags', { skip }, () => {
  const binary = '#!/bin/sh\necho "launched:$AGENTSCM_VERIFIED_INSTALL:$*"\n';
  const sums = `${crypto.createHash('sha256').update(binary).digest('hex')}  agentscm-${target}\n`;
  const curl = `#!/bin/sh
for a; do [ "$prev" = -o ] && out=$a; prev=$a; url=$a; done
case "$url" in */SHA256SUMS) cp "$SUMS" "$out" ;; *) printf '%s' "$TEST_BIN" >"$out" ;; esac
`;
  const stubs = { curl, gh: '#!/bin/sh\n[ "$1" = auth ] && exit 1\nexit 0\n' };
  for (const [args, expected] of [
    [['login'], 'launched:1:login'],
    [['login', '--hub-url', 'https://hub.example'], 'launched:1:login --hub-url https://hub.example'],
    [['--hub-url', 'https://hub.example'], 'launched:1:quickstart --hub-url https://hub.example'],
  ]) {
    const r = run(sums, { TEST_BIN: binary }, stubs, installSh, args);
    assert.equal(r.status, 0, r.stderr);
    assert.match(r.stdout, new RegExp(`^${expected}$`, 'm'));
  }
});

test('install.sh fails on unsupported platforms with supported-platform guidance and no ghcr.io Docker fallback', { skip: process.platform === 'win32' && 'sh required' }, () => {
  const uname = '#!/bin/sh\nif [ "$1" = -s ]; then echo FreeBSD; else echo amd64; fi\n';
  const r = run(fs.readFileSync(fixtureSums, 'utf8'), {}, { uname });
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /agentscm: no AgentSCM release binary for FreeBSD\/amd64\./);
  assert.match(r.stderr, /Prebuilt release binaries are published for Linux \(x86_64, arm64\), macOS \(arm64, x86_64\) and Windows \(x86_64 via npx agentscm\)\./);
  assert.match(r.stderr, /See https:\/\/github\.com\/agentscm\/agentscm\/blob\/v0\.0\.0-test\/docs\/install\.md/);
  assert.doesNotMatch(r.stderr, /ghcr\.io|docker run/i);
});
