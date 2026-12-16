'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { createUriHandler, isTrustedHubOrigin, parseConnectUri, validateHubOrigin } = require('../out/uriHandler.js');

test('validateHubOrigin accepts https and http://127.0.0.1:<port> origins and rejects unsafe inputs', () => {
  assert.deepEqual(validateHubOrigin('https://app.agentscm.ai/'), { ok: true, origin: 'https://app.agentscm.ai' });
  assert.deepEqual(validateHubOrigin('https://dogfood.agentscm.dev'), { ok: true, origin: 'https://dogfood.agentscm.dev' });
  assert.deepEqual(validateHubOrigin('http://127.0.0.1:8080'), { ok: true, origin: 'http://127.0.0.1:8080' });
  assert.deepEqual(validateHubOrigin('http://127.0.0.1:80'), { ok: true, origin: 'http://127.0.0.1:80' });

  for (const bad of [
    '',
    'http://example.com',
    'http://localhost:8080',
    'http://127.0.0.1',
    'http://127.0.0.1:0',
    'http://127.0.0.1:70000',
    'http://127.0.0.2:8080',
    'https://user:pass@app.agentscm.ai',
    'https://app.agentscm.ai/sub/path',
    'https://app.agentscm.ai?token=abc',
    'https://app.agentscm.ai#frag',
    'javascript:alert(1)',
    'https://app.agentscm.ai\n',
  ]) {
    assert.equal(validateHubOrigin(bad).ok, false, `expected reject for ${bad}`);
  }
});

test('parseConnectUri rejects tokens, credentials, fragments, and malformed queries', () => {
  assert.deepEqual(
    parseConnectUri({ path: '/connect', query: 'hub=https%3A%2F%2Fapp.agentscm.ai', fragment: '' }),
    { ok: true, origin: 'https://app.agentscm.ai' },
  );
  for (const uri of [
    { path: '/other', query: 'hub=https://app.agentscm.ai' },
    { path: '/connect', query: 'hub=https://app.agentscm.ai', fragment: 'token=secret' },
    { path: '/connect', query: 'hub=https://app.agentscm.ai&token=secret' },
    { path: '/connect', query: 'hub=https://app.agentscm.ai&access_token=xyz' },
    { path: '/connect', query: 'hub=https://app.agentscm.ai&code=123' },
    { path: '/connect', query: 'hub=https://app.agentscm.ai&extra=1' },
    { path: '/connect', query: 'hub=https://app.agentscm.ai&hub=https://other.example' },
    { path: '/connect', query: '' },
  ]) {
    assert.equal(parseConnectUri(uri).ok, false, `expected reject for ${JSON.stringify(uri)}`);
  }
});

test('isTrustedHubOrigin grants zero-prompt only for first-party origins and already-known Hubs', () => {
  assert.equal(isTrustedHubOrigin('https://app.agentscm.ai'), true);
  assert.equal(isTrustedHubOrigin('https://dogfood.agentscm.dev'), true);
  assert.equal(isTrustedHubOrigin('https://agentscm.dev'), true);
  assert.equal(isTrustedHubOrigin('https://evilagentscm.dev'), false);
  assert.equal(isTrustedHubOrigin('https://app.agentscm.ai:8443'), false);
  assert.equal(isTrustedHubOrigin('https://hub.example.org'), false);
  assert.equal(isTrustedHubOrigin('https://hub.example.org', ['https://hub.example.org/']), true);
  assert.equal(isTrustedHubOrigin('http://127.0.0.1:8080'), false);
  assert.equal(isTrustedHubOrigin('http://127.0.0.1:8080', ['http://127.0.0.1:8080']), true);
  assert.equal(isTrustedHubOrigin('http://127.0.0.1:80', ['http://127.0.0.1:80']), true);
});

test('createUriHandler skips prompt for trusted origins and gates unknown origins on confirmation', async () => {
  const events = [];
  const handler = createUriHandler({
    getKnownHubs: async () => ['https://known.example.com'],
    confirmUnknownHub: async (hub) => {
      events.push(['confirm', hub]);
      return hub === 'https://accepted.example.com';
    },
    connectToHub: async (hub) => {
      events.push(['connect', hub]);
    },
    showError: (msg) => {
      events.push(['error', msg]);
    },
  });

  await handler.handleUri({ path: '/connect', query: 'hub=https%3A%2F%2Fapp.agentscm.ai' });
  await handler.handleUri({ path: '/connect', query: 'hub=https%3A%2F%2Fdogfood.agentscm.dev' });
  await handler.handleUri({ path: '/connect', query: 'hub=https%3A%2F%2Fknown.example.com' });
  await handler.handleUri({ path: '/connect', query: 'hub=https%3A%2F%2Fdeclined.example.com' });
  await handler.handleUri({ path: '/connect', query: 'hub=https%3A%2F%2Faccepted.example.com' });
  await handler.handleUri({ path: '/connect', query: 'hub=https%3A%2F%2Fapp.agentscm.ai&token=leak' });

  assert.deepEqual(events.slice(0, 6), [
    ['connect', 'https://app.agentscm.ai'],
    ['connect', 'https://dogfood.agentscm.dev'],
    ['connect', 'https://known.example.com'],
    ['confirm', 'https://declined.example.com'],
    ['confirm', 'https://accepted.example.com'],
    ['connect', 'https://accepted.example.com'],
  ]);
  assert.equal(events[6][0], 'error');
  assert.match(events[6][1], /credentials or tokens/);

  const errHandler = createUriHandler({
    getKnownHubs: async () => [],
    confirmUnknownHub: async () => true,
    connectToHub: async () => {
      throw new Error('Open a Git repository folder before connecting AgentSCM.');
    },
    showError: (msg) => {
      events.push(['connect-error', msg]);
    },
  });
  await errHandler.handleUri({ path: '/connect', query: 'hub=https%3A%2F%2Fapp.agentscm.ai' });
  assert.equal(events[7][0], 'connect-error');
  assert.match(events[7][1], /Open a Git repository/);
});
