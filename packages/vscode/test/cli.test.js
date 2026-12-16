'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { decodeSnapshot, discoverGitRoot, readStatus } = require('../out/cli.js');

const mkTempDir = (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-cli-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
};

test('decodeSnapshot validates Snapshot v1 contract from client_status.rs', () => {
  const payload = {
    version: 1,
    snapshot_at: 1797374911,
    connections: [
      {
        root: '/work/repo',
        repository: 'agentscm/agentscm',
        hub: 'https://dogfood.agentscm.dev',
        agents: ['cursor'],
        binding: { state: 'current', generation: 'abc123' },
        credential: { kind: 'managed', state: 'available', expires_at: 1797459275 },
        hub_check: {
          state: 'valid',
          checked_at: 1797374910,
          provider: 'github',
          host: 'github.com',
          login: 'alice',
          expires_at: 1797459275,
          shared_conversation_retention_days: 30,
          hub_build: { version: '0.17.0', commit: '7ea7aa79' },
        },
        health: { state: 'renewal_failed', message: 'Hub refused renewal' },
        coverage: 'partial',
        recent_participation: [
          {
            agent: 'cursor',
            state: 'ready',
            mcp_verified: true,
            native_verified: false,
            expires_at: 1797375800,
            next_action: 'Native edit evidence appears after normal work.',
          },
        ],
        capture_mode: 'shared_conversation',
        capture_mismatch: { repository: 'other/repo', hub: 'https://old.example' },
      },
    ],
  };

  const decoded = decodeSnapshot(JSON.stringify(payload));
  assert.equal(decoded.version, 1);
  assert.equal(decoded.connections[0].hub_check.login, 'alice');
  assert.equal(decoded.connections[0].health.state, 'renewal_failed');
  assert.deepEqual(decoded.connections[0].helper_issues, []);

  for (const [hub_check, health] of [
    [{ state: 'skipped' }, { state: 'configured' }],
    [{ state: 'rejected', checked_at: 10 }, { state: 'revoked' }],
    [{ state: 'unavailable', checked_at: 10 }, { state: 'unreachable' }],
    [{ state: 'invalid_response', checked_at: 10 }, { state: 'authenticated' }],
  ]) {
    const base = { ...payload.connections[0], hub_check, health };
    delete base.capture_mode;
    delete base.capture_mismatch;
    const s = decodeSnapshot({ version: 1, snapshot_at: 10, connections: [base] });
    assert.equal(s.connections[0].hub_check.state, hub_check.state);
    assert.equal(s.connections[0].health.state, health.state);
  }

  const future = decodeSnapshot({
    version: 1,
    snapshot_at: 10,
    connections: [{ ...payload.connections[0], health: { state: 'future_health' }, coverage: 'future_cov', hub_check: { state: 'future_check' } }],
  });
  assert.equal(future.connections[0].health.state, 'unknown');
  assert.equal(future.connections[0].coverage, 'unknown');
  assert.equal(future.connections[0].hub_check.state, 'invalid_response');
  assert.throws(() => decodeSnapshot({ version: 2, snapshot_at: 1, connections: [] }), /unsupported version/);
  assert.throws(() => decodeSnapshot({ version: 1, snapshot_at: 1, connections: [{ ...payload.connections[0], root: 123 }] }), /invalid snapshot: root/);
});

test('discoverGitRoot finds regular repos and linked worktree .git files', (t) => {
  const root = mkTempDir(t);
  const worktree = path.join(root, 'wt');
  const nested = path.join(worktree, 'a', 'b');
  fs.mkdirSync(nested, { recursive: true });
  fs.writeFileSync(path.join(worktree, '.git'), 'gitdir: /somewhere/else\n');

  assert.equal(discoverGitRoot(nested), worktree);
  assert.equal(discoverGitRoot(root), null);
});

test('readStatus passes --offline/--check and falls back cleanly for older 0.17.0 CLI', async () => {
  const calls = [];
  const validJson = JSON.stringify({ version: 1, snapshot_at: 10, connections: [] });
  const snap = await readStatus('/bin/agentscm', { offline: true, root: '/work/repo' }, async (_bin, args) => {
    calls.push(args);
    if (args.includes('--offline')) {
      return { status: 2, stdout: '', stderr: "error: unexpected argument '--offline' found", timedOut: false };
    }
    return { status: 0, stdout: validJson, stderr: '', timedOut: false };
  });
  assert.equal(snap.connections.length, 0);
  assert.deepEqual(calls, [
    ['client', 'status', '--offline', '--json', '--root', '/work/repo'],
    ['client', 'status', '--json', '--root', '/work/repo'],
  ]);

  const onlineCalls = [];
  await readStatus('/bin/agentscm', {}, async (_bin, args) => {
    onlineCalls.push(args);
    return { status: 0, stdout: validJson, stderr: '', timedOut: false };
  });
  assert.deepEqual(onlineCalls, [['client', 'status', '--check', '--json']]);
});

test('runCli prepends --no-telemetry, streams stderr lines, and enforces bounded timeouts', async (t) => {
  const { runCli } = require('../out/cli.js');
  const dir = mkTempDir(t);
  const script = path.join(dir, 'fake-agentscm.js');
  fs.writeFileSync(
    script,
    'console.log(JSON.stringify(process.argv.slice(2)));\nconsole.error("line1\\nline2");\n',
  );
  const bin = process.platform === 'win32' ? path.join(dir, 'fake.cmd') : path.join(dir, 'fake.sh');
  fs.writeFileSync(
    bin,
    process.platform === 'win32'
      ? `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`
      : `#!/bin/sh\nexec "${process.execPath}" "${script}" "$@"\n`,
    { mode: 0o755 },
  );

  const stderrLines = [];
  const res = await runCli(bin, ['client', 'status'], { onStderrLine: (l) => stderrLines.push(l) });
  assert.equal(res.status, 0);
  assert.equal(res.timedOut, false);
  assert.deepEqual(JSON.parse(res.stdout), ['--no-telemetry', 'client', 'status']);
  assert.deepEqual(stderrLines, ['line1', 'line2']);

  const slowScript = path.join(dir, 'slow.js');
  fs.writeFileSync(slowScript, 'setTimeout(() => {}, 5000);\n');
  const slowBin = process.platform === 'win32' ? path.join(dir, 'slow.cmd') : path.join(dir, 'slow.sh');
  fs.writeFileSync(
    slowBin,
    process.platform === 'win32'
      ? `@echo off\r\n"${process.execPath}" "${slowScript}"\r\n`
      : `#!/bin/sh\nexec "${process.execPath}" "${slowScript}"\n`,
    { mode: 0o755 },
  );
  const timed = await runCli(slowBin, ['status'], { timeoutMs: 50 });
  assert.equal(timed.timedOut, true);
});
