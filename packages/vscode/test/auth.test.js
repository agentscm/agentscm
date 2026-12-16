'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { collectKnownHubs, connectWorkspace, extractSignInPrompt, isRemoteHeadless, signIn } = require('../out/auth.js');

const mkTempDir = (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-auth-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
};

test('isRemoteHeadless detects SSH, remote hosts, and headless Linux', () => {
  assert.equal(isRemoteHeadless({ SSH_CONNECTION: '1 2 3 4' }, undefined, 'darwin'), true);
  assert.equal(isRemoteHeadless({ AGENTSCM_NO_BROWSER: '1' }, undefined, 'darwin'), true);
  assert.equal(isRemoteHeadless({}, 'ssh-remote', 'darwin'), true);
  assert.equal(isRemoteHeadless({ DISPLAY: ':0' }, 'wsl', 'linux'), false);
  assert.equal(isRemoteHeadless({}, 'wsl', 'linux'), true);
  assert.equal(isRemoteHeadless({}, undefined, 'linux'), true);
  assert.equal(isRemoteHeadless({ DISPLAY: ':0' }, undefined, 'linux'), false);
  assert.equal(isRemoteHeadless({}, undefined, 'darwin'), false);
});

test('extractSignInPrompt handles device-code and exact hub_cli loopback output without false positives', () => {
  const step1 = extractSignInPrompt('Open this URL in any browser to sign in (verify code ABCD-1234):');
  assert.equal(step1.pendingCode, 'ABCD-1234');
  const step2 = extractSignInPrompt('https://dogfood.agentscm.dev/device/verify.', step1.pendingCode);
  assert.deepEqual(step2.prompt, { url: 'https://dogfood.agentscm.dev/device/verify', code: 'ABCD-1234' });
  assert.deepEqual(
    extractSignInPrompt('open https://github.com/login/device and enter the code WXYZ-9999').prompt,
    { url: 'https://github.com/login/device', code: 'WXYZ-9999' },
  );

  // Exact hub_cli.rs:1766-1775 loopback output (both open=true and open=false)
  for (const intro of [
    'Signing in to https://dogfood.agentscm.dev in your browser. If it did not open, open this URL:',
    'Open this URL in a browser on this computer to sign in to https://dogfood.agentscm.dev:',
  ]) {
    assert.deepEqual(extractSignInPrompt(intro), {});
  }
  const loginUrl = 'https://dogfood.agentscm.dev/v1/hub/login/github?cli_port=41234&cli_challenge=abc123';
  assert.deepEqual(extractSignInPrompt(loginUrl).prompt, { url: loginUrl });
  assert.deepEqual(extractSignInPrompt('Waiting for the browser (up to 5 minutes)…'), {});

  // Reject userinfo-spoofed loopback and untrusted third-party HTTPS URLs
  assert.deepEqual(extractSignInPrompt('http://127.0.0.1:80@evil.com/login', undefined, 'https://dogfood.agentscm.dev'), {});
  assert.deepEqual(extractSignInPrompt('https://evil.com/login', undefined, 'https://dogfood.agentscm.dev'), {});
  assert.deepEqual(
    extractSignInPrompt('http://127.0.0.1:41234/callback', undefined, 'https://dogfood.agentscm.dev').prompt,
    { url: 'http://127.0.0.1:41234/callback' },
  );
});

test('collectKnownHubs merges configured Hub, status connections, and saved sessions', async () => {
  const snapshot = JSON.stringify({
    version: 1,
    snapshot_at: 100,
    connections: [{
      root: '/repo',
      repository: 'a/b',
      hub: 'https://conn.example.com/',
      agents: [],
      binding: { state: 'current' },
      credential: { kind: 'external', state: 'available' },
      hub_check: { state: 'skipped' },
      health: { state: 'configured' },
      coverage: 'unknown',
      recent_participation: [],
    }],
  });
  const hubs = await collectKnownHubs('/bin/agentscm', 'https://cfg.example.com/', async (_bin, args) => {
    if (args[0] === 'client') return { status: 0, stdout: snapshot, stderr: '', timedOut: false };
    return { status: 0, stdout: 'https://sess.example.com default expires=999\n', stderr: '', timedOut: false };
  });
  assert.deepEqual(hubs, ['https://cfg.example.com', 'https://conn.example.com', 'https://sess.example.com']);
});

test('signIn and connectWorkspace orchestrate device login, auto-connect, and --replace confirmation', async (t) => {
  const repo = mkTempDir(t);
  fs.mkdirSync(path.join(repo, '.git'));
  const sub = path.join(repo, 'packages', 'app');
  fs.mkdirSync(sub, { recursive: true });

  const calls = [];
  const prompts = [];
  await signIn('/bin/agentscm', 'https://dogfood.agentscm.dev', {
    useDevice: true,
    onPrompt: (p) => prompts.push(p),
    runner: async (_bin, args, opts) => {
      calls.push(args);
      opts?.onStderrLine?.('open https://github.com/login/device and enter the code CODE-1234');
      return { status: 0, stdout: '', stderr: '', timedOut: false };
    },
  });
  assert.deepEqual(calls, [['hub', 'login', '--hub', 'https://dogfood.agentscm.dev', '--device']]);
  assert.deepEqual(prompts, [{ url: 'https://github.com/login/device', code: 'CODE-1234' }]);

  const autoRes = await connectWorkspace('/bin/agentscm', sub, {
    runner: async (_bin, args) => {
      assert.deepEqual(args, ['client', 'auto-connect', '--root', repo]);
      return { status: 0, stdout: JSON.stringify({ result: 'connected', repository: 'acme/widgets' }), stderr: '', timedOut: false };
    },
  });
  assert.deepEqual(autoRes, { hub: 'auto-connected', repository: 'acme/widgets', status: 'connected' });

  const connectCalls = [];
  const replaceRes = await connectWorkspace('/bin/agentscm', sub, {
    hubOrigin: 'https://hub.example.org',
    confirmReplace: async () => true,
    runner: async (_bin, args) => {
      connectCalls.push(args);
      if (args.includes('--replace')) return { status: 0, stdout: '', stderr: '', timedOut: false };
      return { status: 1, stdout: '', stderr: 'different connection exists, pass --replace', timedOut: false };
    },
  });
  assert.equal(replaceRes.status, 'connected');
  assert.deepEqual(connectCalls, [
    ['client', 'connect', '--hub', 'https://hub.example.org', '--root', repo],
    ['client', 'connect', '--hub', 'https://hub.example.org', '--root', repo, '--replace'],
  ]);

  const authFallbackCalls = [];
  let signedIn = false;
  const fallbackRes = await connectWorkspace('/bin/agentscm', sub, {
    hubOrigin: 'https://hub.example.org',
    runner: async (_bin, args) => {
      authFallbackCalls.push(args);
      if (args[0] === 'hub' && args[1] === 'login') {
        signedIn = true;
        return { status: 0, stdout: '', stderr: '', timedOut: false };
      }
      if (args[0] === 'client' && args[1] === 'connect' && !signedIn) {
        return { status: 1, stdout: '', stderr: 'not signed in; run agentscm hub login', timedOut: false };
      }
      return { status: 0, stdout: '', stderr: '', timedOut: false };
    },
  });
  assert.equal(fallbackRes.status, 'connected');
  assert.deepEqual(authFallbackCalls, [
    ['client', 'connect', '--hub', 'https://hub.example.org', '--root', repo],
    ['hub', 'login', '--hub', 'https://hub.example.org'],
    ['client', 'connect', '--hub', 'https://hub.example.org', '--root', repo],
  ]);

  const declinedRes = await connectWorkspace('/bin/agentscm', sub, {
    hubOrigin: 'https://hub.example.org',
    confirmReplace: async () => false,
    runner: async () => ({ status: 1, stdout: '', stderr: 'different connection exists, pass --replace', timedOut: false }),
  });
  assert.deepEqual(declinedRes, { hub: 'https://hub.example.org', status: 'cancelled' });
});
