'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {
  MCP_PROVIDER_ID,
  copilotMcpConfigPath,
  detectIdeHost,
  hasCopilotAgentscmMcp,
  isCopilotHost,
  maybeAutoSetupHost,
  parseJsonc,
  parseRepoFromRemoteUrl,
  readOriginRepo,
  registerMcpProvider,
  setupHostMcp,
} = require('../out/mcpProvider.js');

const mkTempDir = (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-mcp-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
};

const mkGitRepo = (dir, remoteUrl) => {
  fs.mkdirSync(path.join(dir, '.git'), { recursive: true });
  if (remoteUrl) {
    fs.writeFileSync(path.join(dir, '.git', 'config'), `[core]\n\trepositoryformatversion = 0\n[remote "origin"]\n\turl = ${remoteUrl}\n`);
  }
};

const makeMockLm = () => {
  const providers = new Map();
  let disposed = false;
  return {
    providers,
    isDisposed: () => disposed,
    lm: {
      registerMcpServerDefinitionProvider: (id, provider) => {
        providers.set(id, provider);
        return { dispose: () => { disposed = true; providers.delete(id); } };
      },
    },
  };
};

const stdFactories = {
  createStdio: (label, command, args, env, cwdPath) => ({ kind: 'stdio', label, command, args, env, cwdPath }),
  createHttp: (label, uri, headers) => ({ kind: 'http', label, uri, headers }),
};

test('registerMcpProvider generates stdio definitions deduplicated per workspace git root and respects hooks env', async (t) => {
  const root = mkTempDir(t);
  const repoA = path.join(root, 'repo-a');
  const subA = path.join(repoA, 'packages', 'ui');
  const repoB = path.join(root, 'repo-b');
  const nonGit = path.join(root, 'plain');
  mkGitRepo(repoA);
  fs.mkdirSync(subA, { recursive: true });
  mkGitRepo(repoB);
  fs.mkdirSync(nonGit, { recursive: true });

  const home = path.join(root, 'home');
  const copilotHome = path.join(root, 'copilot');
  fs.mkdirSync(path.join(copilotHome, 'hooks'), { recursive: true });

  // Single root deduplicates subfolder + repo root into one server
  const singleMock = makeMockLm();
  const single = registerMcpProvider({
    getBootstrap: async () => ({ mode: 'binary', binaryPath: '/bin/agentscm', source: 'path' }),
    getWorkspaceDirs: () => [subA, repoA, nonGit],
    getConfig: () => ({ hubUrl: '', forceProvider: false }),
    appName: 'Visual Studio Code',
    uriScheme: 'vscode',
    homeDir: home,
    env: { COPILOT_HOME: copilotHome },
    lm: singleMock.lm,
    ...stdFactories,
  });
  assert.equal(single.supported, true);
  assert.equal(singleMock.providers.has(MCP_PROVIDER_ID), true);
  const singleDefs = await singleMock.providers.get(MCP_PROVIDER_ID).provideMcpServerDefinitions({});
  assert.deepEqual(singleDefs, [{
    kind: 'stdio',
    label: 'AgentSCM',
    command: '/bin/agentscm',
    args: ['--no-telemetry', 'client', 'mcp', '--root', repoA],
    env: {},
    cwdPath: repoA,
  }]);
  assert.equal(single.getState().mode, 'stdio');
  assert.equal(single.getState().serverCount, 1);

  // When Copilot hooks file exists, AGENTSCM_MCP_HOOKS=1 is passed and multi-root labels include repo names
  fs.writeFileSync(path.join(copilotHome, 'hooks', 'agentscm-client.json'), '{}');
  const multiMock = makeMockLm();
  const multi = registerMcpProvider({
    getBootstrap: async () => ({ mode: 'binary', binaryPath: '/bin/agentscm', source: 'path' }),
    getWorkspaceDirs: () => [subA, repoB, nonGit],
    getConfig: () => ({ hubUrl: '', forceProvider: false }),
    appName: 'Visual Studio Code',
    uriScheme: 'vscode',
    hasExtension: (id) => id === 'github.copilot-chat',
    homeDir: home,
    env: { COPILOT_HOME: copilotHome, XDG_CONFIG_HOME: '/tmp/xdg' },
    lm: multiMock.lm,
    ...stdFactories,
  });
  const multiDefs = await multi.provideDefinitions();
  assert.deepEqual(multiDefs, [
    { kind: 'stdio', label: 'AgentSCM (repo-a)', command: '/bin/agentscm', args: ['--no-telemetry', 'client', 'mcp', '--root', repoA], env: { XDG_CONFIG_HOME: '/tmp/xdg', AGENTSCM_MCP_HOOKS: '1' }, cwdPath: repoA },
    { kind: 'stdio', label: 'AgentSCM (repo-b)', command: '/bin/agentscm', args: ['--no-telemetry', 'client', 'mcp', '--root', repoB], env: { XDG_CONFIG_HOME: '/tmp/xdg', AGENTSCM_MCP_HOOKS: '1' }, cwdPath: repoB },
  ]);
  assert.deepEqual(await multi.provideDefinitions({ isCancellationRequested: true }), []);

  // Refresh emits onDidChangeMcpServerDefinitions and dispose unregisters
  let changes = 0;
  multiMock.providers.get(MCP_PROVIDER_ID).onDidChangeMcpServerDefinitions(() => { changes++; });
  await multi.refresh();
  assert.equal(changes, 1);
  multi.dispose();
  assert.equal(multiMock.isDisposed(), true);
});

test('Copilot duplicate-MCP guard tolerates JSONC/trailing commas, exposes suppressed state, and honors forceProvider', async (t) => {
  const root = mkTempDir(t);
  const home = path.join(root, 'home');
  const copilotHome = path.join(root, 'custom-copilot');
  const repo = path.join(root, 'repo');
  mkGitRepo(repo);
  fs.mkdirSync(path.join(home, '.copilot'), { recursive: true });
  fs.mkdirSync(copilotHome, { recursive: true });

  // Verify JSONC parsing with BOM, comments, URLs inside strings, and trailing commas; reject invalid trailing comma after '{'
  const jsonc = '\uFEFF{\n  // Copilot MCP servers\n  "mcpServers": {\n    "other": { "url": "https://hub.example.com/a//b/*c*/", "note": "keep,}", },\n    /* active agentscm */\n    "agentscm": {\n      "type": "local",\n      "command": "/usr/local/bin/agentscm",\n      "args": ["--no-telemetry", "client", "mcp",],\n    },\n  },\n}\n';
  assert.equal(parseJsonc(jsonc).mcpServers.other.url, 'https://hub.example.com/a//b/*c*/');
  assert.throws(() => parseJsonc('{,}'));
  assert.throws(() => parseJsonc('[1,,]'));

  const defaultCfg = path.join(home, '.copilot', 'mcp-config.json');
  fs.writeFileSync(defaultCfg, jsonc);
  assert.equal(copilotMcpConfigPath({}, home), defaultCfg);
  assert.equal(hasCopilotAgentscmMcp({ homeDir: home, env: {} }), true);

  const envCfg = path.join(copilotHome, 'mcp-config.json');
  fs.writeFileSync(envCfg, '{ "servers": { "agentscm": { "command": "agentscm", "disabled": true } } }');
  assert.equal(hasCopilotAgentscmMcp({ env: { COPILOT_HOME: copilotHome }, homeDir: home }), false);
  fs.writeFileSync(envCfg, '{ "servers": { "agentscm": { "command": "agentscm" } } }');
  assert.equal(hasCopilotAgentscmMcp({ env: { COPILOT_HOME: copilotHome }, homeDir: home }), true);

  // Suppress on VS Code Copilot host unless forceProvider is enabled
  let forceProvider = false;
  const mock = makeMockLm();
  const ctrl = registerMcpProvider({
    getBootstrap: async () => ({ mode: 'binary', binaryPath: '/bin/agentscm', source: 'setting' }),
    getWorkspaceDirs: () => [repo],
    getConfig: () => ({ hubUrl: '', forceProvider }),
    appName: 'Visual Studio Code',
    uriScheme: 'vscode',
    hasExtension: (id) => id === 'github.copilot-chat',
    homeDir: home,
    env: { COPILOT_HOME: copilotHome },
    lm: mock.lm,
    ...stdFactories,
  });
  assert.deepEqual(await ctrl.provideDefinitions(), []);
  assert.deepEqual(ctrl.getState(), {
    supported: true,
    suppressedDuplicateCopilotMcp: true,
    mode: 'suppressed',
    serverCount: 0,
    detectedHost: 'copilot',
  });

  forceProvider = true;
  const forced = await ctrl.provideDefinitions();
  assert.equal(forced.length, 1);
  assert.equal(ctrl.getState().suppressedDuplicateCopilotMcp, false);
  assert.equal(ctrl.getState().mode, 'stdio');

  // Non-Copilot host (Cursor or VS Code without Copilot extension) does NOT suppress
  const nonCopilot = registerMcpProvider({
    getBootstrap: async () => ({ mode: 'binary', binaryPath: '/bin/agentscm', source: 'path' }),
    getWorkspaceDirs: () => [repo],
    getConfig: () => ({ hubUrl: '', forceProvider: false }),
    appName: 'Visual Studio Code',
    uriScheme: 'vscode',
    hasExtension: () => false,
    homeDir: home,
    lm: makeMockLm().lm,
    ...stdFactories,
  });
  assert.equal((await nonCopilot.provideDefinitions()).length, 1);
  assert.equal(nonCopilot.getState().suppressedDuplicateCopilotMcp, false);
});

test('remote-mcp-fallback builds McpHttpServerDefinition with /mcp and X-AgentSCM-Repo from HTTPS & SSH remotes', async (t) => {
  assert.equal(parseRepoFromRemoteUrl('https://github.com/agentscm/agentscm.git'), 'agentscm/agentscm');
  assert.equal(parseRepoFromRemoteUrl('https://github.com/agentscm/agentscm/'), 'agentscm/agentscm');
  assert.equal(parseRepoFromRemoteUrl('git@github.com:agentscm/monorepo.git'), 'agentscm/monorepo');
  assert.equal(parseRepoFromRemoteUrl('ssh://git@ssh.github.com:443/org/sub/repo.git'), 'org/sub/repo');
  assert.equal(parseRepoFromRemoteUrl('file:///tmp/repo'), null);
  assert.equal(parseRepoFromRemoteUrl('https://github.com/only-owner'), null);
  assert.equal(parseRepoFromRemoteUrl('git@github.com:../escape.git'), null);

  const root = mkTempDir(t);
  const sshRepo = path.join(root, 'ssh-repo');
  mkGitRepo(sshRepo, 'git@github.com:acme/widgets.git');
  assert.equal(readOriginRepo(sshRepo), 'acme/widgets');

  // Linked worktree with commondir pointing back to main .git
  const mainRepo = path.join(root, 'main-repo');
  mkGitRepo(mainRepo, 'https://github.com/agentscm/platform.git');
  const wt = path.join(root, 'wt');
  const wtGitDir = path.join(mainRepo, '.git', 'worktrees', 'wt');
  fs.mkdirSync(wtGitDir, { recursive: true });
  fs.mkdirSync(wt, { recursive: true });
  fs.writeFileSync(path.join(wt, '.git'), `gitdir: ${wtGitDir}\n`);
  fs.writeFileSync(path.join(wtGitDir, 'commondir'), '../..\n');
  assert.equal(readOriginRepo(wt), 'agentscm/platform');

  let hubUrl = 'https://dogfood.agentscm.dev/';
  const ctrl = registerMcpProvider({
    getBootstrap: async () => ({ mode: 'remote-mcp-fallback', reason: 'autoBootstrap disabled' }),
    getWorkspaceDirs: () => [sshRepo, wt],
    getConfig: () => ({ hubUrl, forceProvider: false }),
    lm: makeMockLm().lm,
    ...stdFactories,
  });
  assert.deepEqual(await ctrl.provideDefinitions(), [
    { kind: 'http', label: 'AgentSCM (acme/widgets)', uri: 'https://dogfood.agentscm.dev/mcp', headers: { 'X-AgentSCM-Repo': 'acme/widgets' } },
    { kind: 'http', label: 'AgentSCM (agentscm/platform)', uri: 'https://dogfood.agentscm.dev/mcp', headers: { 'X-AgentSCM-Repo': 'agentscm/platform' } },
  ]);
  assert.equal(ctrl.getState().mode, 'remote-http');

  // Reject insecure/invalid hub URL
  hubUrl = 'http://evil.example';
  assert.deepEqual(await ctrl.provideDefinitions(), []);
  assert.equal(ctrl.getState().mode, 'none');
});

test('handles missing vscode.lm gracefully, maps IDE hosts, and runs background client setup when connected', async (t) => {
  assert.equal(detectIdeHost({ appName: 'Cursor', uriScheme: 'cursor' }), 'cursor');
  assert.equal(detectIdeHost({ appName: 'Windsurf', uriScheme: 'windsurf' }), 'windsurf');
  assert.equal(detectIdeHost({ appName: 'Antigravity', uriScheme: 'antigravity' }), 'antigravity');
  assert.equal(detectIdeHost({ appName: 'Visual Studio Code', hasExtension: (id) => id === 'saoudrizwan.claude-dev' }), 'cline');
  assert.equal(detectIdeHost({ appName: 'Visual Studio Code', hasExtension: (id) => id === 'rooveterinaryinc.roo-cline' }), 'roo');
  assert.equal(detectIdeHost({ appName: 'Visual Studio Code', uriScheme: 'vscode' }), undefined);
  assert.equal(isCopilotHost({ appName: 'Cursor', uriScheme: 'cursor' }), false);
  assert.equal(isCopilotHost({ appName: 'Visual Studio Code', uriScheme: 'vscode' }), true);

  const root = mkTempDir(t);
  const repo = path.join(root, 'repo');
  mkGitRepo(repo);

  // Missing vscode.lm or throwing registration never throws
  const unsupported = registerMcpProvider({
    getBootstrap: async () => ({ mode: 'binary', binaryPath: '/bin/agentscm', source: 'path' }),
    getWorkspaceDirs: () => [repo],
    getConfig: () => ({ hubUrl: '', forceProvider: false }),
    appName: 'Antigravity',
    uriScheme: 'antigravity',
    ...stdFactories,
  });
  assert.equal(unsupported.supported, false);
  assert.deepEqual(unsupported.getState(), {
    supported: false,
    suppressedDuplicateCopilotMcp: false,
    mode: 'unsupported',
    serverCount: 0,
    detectedHost: 'antigravity',
  });
  const throwing = registerMcpProvider({
    getBootstrap: async () => ({ mode: 'binary', binaryPath: '/bin/agentscm', source: 'path' }),
    getWorkspaceDirs: () => [repo],
    getConfig: () => ({ hubUrl: '', forceProvider: false }),
    lm: { registerMcpServerDefinitionProvider: () => { throw new Error('unsupported'); } },
    ...stdFactories,
  });
  assert.equal(throwing.supported, false);

  // setupHostMcp passes client setup --agent <host> --root <gitRoot> (without invalid --user flag)
  const calls = [];
  const res = await setupHostMcp('/bin/agentscm', repo, {
    host: 'cursor',
    runner: async (_bin, args) => { calls.push(args); return { status: 0, stdout: '', stderr: '', timedOut: false }; },
  });
  assert.deepEqual(res, { host: 'cursor', gitRoot: repo });
  assert.deepEqual(calls, [['client', 'setup', '--agent', 'cursor', '--root', repo]]);

  // maybeAutoSetupHost skips when lm is supported or checkout is unconnected, runs once when unsupported & connected
  const seen = new Set();
  const snapEmpty = JSON.stringify({ version: 1, snapshot_at: 1, connections: [] });
  const snapConn = JSON.stringify({
    version: 1,
    snapshot_at: 1,
    connections: [{ root: repo, repository: 'a/b', hub: 'https://h.example', agents: [], binding: { state: 'current' }, credential: { kind: 'managed', state: 'available' }, hub_check: { state: 'skipped' }, health: { state: 'configured' }, coverage: 'unknown', recent_participation: [] }],
  });
  const autoCalls = [];
  assert.equal(await maybeAutoSetupHost({ supported: true, host: 'cursor', binaryPath: '/bin/agentscm', workspaceDir: repo, seen, runner: async () => ({ status: 0, stdout: snapConn, stderr: '', timedOut: false }) }), false);
  assert.equal(await maybeAutoSetupHost({ supported: false, host: 'antigravity', binaryPath: '/bin/agentscm', workspaceDir: repo, seen, runner: async () => ({ status: 0, stdout: snapEmpty, stderr: '', timedOut: false }) }), false);
  assert.equal(seen.size, 0);

  const runner = async (_bin, args) => {
    autoCalls.push(args);
    if (args[1] === 'status') return { status: 0, stdout: snapConn, stderr: '', timedOut: false };
    return { status: 0, stdout: '', stderr: '', timedOut: false };
  };
  assert.equal(await maybeAutoSetupHost({ supported: false, host: 'antigravity', binaryPath: '/bin/agentscm', workspaceDir: repo, seen, runner }), true);
  assert.equal(await maybeAutoSetupHost({ supported: false, host: 'antigravity', binaryPath: '/bin/agentscm', workspaceDir: repo, seen, runner }), false);
  assert.deepEqual(autoCalls, [
    ['client', 'status', '--offline', '--json', '--root', repo],
    ['client', 'setup', '--agent', 'antigravity', '--root', repo],
  ]);
});
