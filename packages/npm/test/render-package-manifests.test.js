'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const scriptPath = path.resolve(__dirname, '../../../.github/render-package-manifests.js');
const npmPkgPath = path.resolve(__dirname, '../package.json');
const wxsPath = path.resolve(__dirname, '../../../tools/packaging/windows/AgentSCM.wxs');

const CLI_DIGESTS = {
  'agentscm-aarch64-apple-darwin': '11'.repeat(32),
  'agentscm-x86_64-apple-darwin': '22'.repeat(32),
  'agentscm-aarch64-unknown-linux-musl': '33'.repeat(32),
  'agentscm-x86_64-unknown-linux-musl': '44'.repeat(32),
  'agentscm-x86_64-pc-windows-msvc.exe': '55'.repeat(32),
};

function makeInstallerDigests(version) {
  return {
    [`AgentSCM-${version}-macos-arm64.dmg`]: 'aa'.repeat(32),
    [`AgentSCM-${version}-macos-x86_64.dmg`]: 'bb'.repeat(32),
    [`AgentSCM-${version}-macos-arm64.pkg`]: 'cc'.repeat(32),
    [`AgentSCM-${version}-macos-x86_64.pkg`]: 'dd'.repeat(32),
    [`AgentSCM-${version}-windows-x86_64.msi`]: 'ef'.repeat(32),
  };
}

function formatSums(map) {
  return `${Object.entries(map)
    .map(([asset, sha]) => `${sha}  ${asset}`)
    .join('\n')}\n`;
}

function runRenderer(cwd, args) {
  return spawnSync(process.execPath, [scriptPath, ...args], {
    cwd,
    encoding: 'utf8',
    env: { PATH: process.env.PATH },
  });
}

function listFilesRecursive(dir, baseDir = dir) {
  if (!fs.existsSync(dir)) {
    return [];
  }
  const results = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      results.push(...listFilesRecursive(full, baseDir));
    } else {
      results.push(path.relative(baseDir, full).split(path.sep).join('/'));
    }
  }
  return results.sort();
}

function extractRubyBlock(source, indent, blockHeader) {
  const escaped = blockHeader.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const re = new RegExp(`^${indent}${escaped} do\\n([\\s\\S]*?)\\n${indent}end$`, 'm');
  const match = re.exec(source);
  assert.ok(match, `missing block "${indent}${blockHeader} do ... end"`);
  return match[1];
}

test('render-package-manifests renders deterministic Homebrew Cask, Formula, and Winget 1.6.0 manifests', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-render-manifests-ok-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));

  const version = '0.21.0-rc.1';
  const repo = 'agentscm/agentscm';
  const sumsPath = path.join(root, 'SHA256SUMS');
  const instSumsPath = path.join(root, 'INSTALLER_SHA256SUMS');
  const outA = path.join(root, 'out-a');
  const outB = path.join(root, 'out-b');

  fs.writeFileSync(sumsPath, formatSums(CLI_DIGESTS));
  fs.writeFileSync(instSumsPath, formatSums(makeInstallerDigests(version)));

  const argsA = [
    '--version', version,
    '--repo', repo,
    '--sums', sumsPath,
    '--installer-sums', instSumsPath,
    '--out-dir', outA,
  ];
  const resA = runRenderer(root, argsA);
  assert.equal(resA.status, 0, resA.stderr);

  const resB = runRenderer(root, [
    '--out-dir', outB,
    '--installer-sums', instSumsPath,
    '--sums', sumsPath,
    '--repo', repo,
    '--version', version,
  ]);
  assert.equal(resB.status, 0, resB.stderr);

  const expectedRelFiles = [
    'homebrew/Casks/agentscm.rb',
    'homebrew/Formula/agentscm.rb',
    'winget/AgentSCM.AgentSCM.installer.yaml',
    'winget/AgentSCM.AgentSCM.locale.en-US.yaml',
    'winget/AgentSCM.AgentSCM.yaml',
  ];
  assert.deepEqual(listFilesRecursive(outA), expectedRelFiles);
  assert.deepEqual(listFilesRecursive(outB), expectedRelFiles);

  // Byte-for-byte determinism regardless of CLI flag ordering
  for (const rel of expectedRelFiles) {
    assert.deepEqual(
      fs.readFileSync(path.join(outA, rel)),
      fs.readFileSync(path.join(outB, rel)),
      `non-deterministic output in ${rel}`,
    );
  }

  // Verify Homebrew Cask: scoped digest-to-arch pairing and ~/.agentscm safety invariant
  const cask = fs.readFileSync(path.join(outA, 'homebrew/Casks/agentscm.rb'), 'utf8');
  assert.match(cask, new RegExp(`^  version "${version.replace(/\./g, '\\.')}"$`, 'm'));
  const caskArm = extractRubyBlock(cask, '  ', 'on_arm');
  const caskIntel = extractRubyBlock(cask, '  ', 'on_intel');
  assert.ok(caskArm.includes(`sha256 "${'aa'.repeat(32)}"`));
  assert.ok(
    caskArm.includes(
      `url "https://github.com/${repo}/releases/download/v#{version}/AgentSCM-#{version}-macos-arm64.dmg"`,
    ),
  );
  assert.equal(caskArm.includes('bb'.repeat(32)), false);
  assert.equal(caskArm.includes('x86_64'), false);

  assert.ok(caskIntel.includes(`sha256 "${'bb'.repeat(32)}"`));
  assert.ok(
    caskIntel.includes(
      `url "https://github.com/${repo}/releases/download/v#{version}/AgentSCM-#{version}-macos-x86_64.dmg"`,
    ),
  );
  assert.equal(caskIntel.includes('aa'.repeat(32)), false);
  assert.equal(caskIntel.includes('arm64'), false);
  assert.equal(cask.includes('~/.agentscm'), false, 'cask zap must never touch ~/.agentscm');

  // Verify Homebrew Formula: scoped OS + arch block digest/URL pairing so swapped digests fail
  const formula = fs.readFileSync(path.join(outA, 'homebrew/Formula/agentscm.rb'), 'utf8');
  const macosBlock = extractRubyBlock(formula, '  ', 'on_macos');
  const linuxBlock = extractRubyBlock(formula, '  ', 'on_linux');
  const formulaPairs = [
    [extractRubyBlock(macosBlock, '    ', 'on_arm'), 'agentscm-aarch64-apple-darwin'],
    [extractRubyBlock(macosBlock, '    ', 'on_intel'), 'agentscm-x86_64-apple-darwin'],
    [extractRubyBlock(linuxBlock, '    ', 'on_arm'), 'agentscm-aarch64-unknown-linux-musl'],
    [extractRubyBlock(linuxBlock, '    ', 'on_intel'), 'agentscm-x86_64-unknown-linux-musl'],
  ];
  for (const [block, target] of formulaPairs) {
    assert.ok(
      block.includes(`url "https://github.com/${repo}/releases/download/v${version}/${target}"`),
      `formula block missing URL for ${target}`,
    );
    assert.ok(
      block.includes(`sha256 "${CLI_DIGESTS[target]}"`),
      `formula block missing paired sha256 for ${target}`,
    );
    for (const [otherTarget, otherDigest] of Object.entries(CLI_DIGESTS)) {
      if (otherTarget !== target) {
        assert.equal(
          block.includes(otherDigest),
          false,
          `formula block for ${target} unexpectedly contained digest for ${otherTarget}`,
        );
      }
    }
  }

  // If Ruby is installed on the runner/host, syntax-check both Ruby manifests with `ruby -c`
  const rubyProbe = spawnSync('ruby', ['--version'], { encoding: 'utf8' });
  if (rubyProbe.status === 0) {
    for (const rbRel of ['homebrew/Casks/agentscm.rb', 'homebrew/Formula/agentscm.rb']) {
      const rbCheck = spawnSync('ruby', ['-c', path.join(outA, rbRel)], { encoding: 'utf8' });
      assert.equal(rbCheck.status, 0, `${rbRel} failed ruby -c: ${rbCheck.stderr}`);
    }
  }

  // Verify Winget manifests: version propagation, core MSI DisplayVersion derivation, uppercase SHA256, and cross-file parity
  const wingetVer = fs.readFileSync(path.join(outA, 'winget/AgentSCM.AgentSCM.yaml'), 'utf8');
  const wingetInst = fs.readFileSync(
    path.join(outA, 'winget/AgentSCM.AgentSCM.installer.yaml'),
    'utf8',
  );
  const wingetLocale = fs.readFileSync(
    path.join(outA, 'winget/AgentSCM.AgentSCM.locale.en-US.yaml'),
    'utf8',
  );
  for (const yamlDoc of [wingetVer, wingetInst, wingetLocale]) {
    assert.ok(yamlDoc.includes(`PackageVersion: ${version}\n`));
  }
  assert.ok(wingetInst.includes('DisplayVersion: 0.21.0\n'));
  assert.match(
    wingetInst,
    new RegExp(
      `Installers:\\n  - Architecture: x64\\n    InstallerUrl: https://github\\.com/${repo}/releases/download/v${version.replace(/\./g, '\\.')}/AgentSCM-${version.replace(/\./g, '\\.')}-windows-x86_64\\.msi\\n    InstallerSha256: ${'EF'.repeat(32)}\\n`,
    ),
  );
  assert.doesNotMatch(wingetInst, /InstallerSha256:.*[a-f]/);
  assert.match(
    wingetInst,
    /UpgradeCode: '\{[0-9A-F]{8}-[0-9A-F]{4}-4[0-9A-F]{3}-[89AB][0-9A-F]{3}-[0-9A-F]{12}\}'\n/,
  );

  // Verify UpgradeCode parity with AgentSCM.wxs when running inside the monorepo checkout
  // (skipped gracefully in the zero-source staged public tree where engine/tools/ is absent).
  if (fs.existsSync(wxsPath)) {
    const wxs = fs.readFileSync(wxsPath, 'utf8');
    const wxsMatch = /UpgradeCode="([0-9A-F-]+)"/.exec(wxs);
    assert.ok(wxsMatch, 'UpgradeCode attribute missing in AgentSCM.wxs');
    assert.ok(
      wingetInst.includes(`UpgradeCode: '{${wxsMatch[1]}}'`),
      `Winget UpgradeCode does not match AgentSCM.wxs (${wxsMatch[1]})`,
    );
  }

  const npmPkg = JSON.parse(fs.readFileSync(npmPkgPath, 'utf8'));
  assert.ok(wingetLocale.includes(`License: ${npmPkg.license}\n`));
  assert.ok(wingetLocale.includes(`LicenseUrl: https://github.com/${repo}/blob/v${version}/LICENSE\n`));
});

test('render-package-manifests fails closed and writes zero partial files on invalid CLI arguments', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-render-manifests-badargs-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));

  const version = '0.21.0';
  const sumsPath = path.join(root, 'SHA256SUMS');
  const instSumsPath = path.join(root, 'INSTALLER_SHA256SUMS');
  fs.writeFileSync(sumsPath, formatSums(CLI_DIGESTS));
  fs.writeFileSync(instSumsPath, formatSums(makeInstallerDigests(version)));

  const cases = [
    ['missing required --out-dir', ['--version', version, '--repo', 'agentscm/agentscm', '--sums', sumsPath, '--installer-sums', instSumsPath]],
    ['unknown flag', ['--version', version, '--repo', 'agentscm/agentscm', '--sums', sumsPath, '--installer-sums', instSumsPath, '--out-dir', path.join(root, 'o1'), '--extra', '1']],
    ['duplicate flag', ['--version', version, '--version', version, '--repo', 'agentscm/agentscm', '--sums', sumsPath, '--installer-sums', instSumsPath, '--out-dir', path.join(root, 'o2')]],
    ['missing flag value before next flag', ['--version', '--repo', 'agentscm/agentscm', '--sums', sumsPath, '--installer-sums', instSumsPath, '--out-dir', path.join(root, 'o3')]],
    ['leading v on version', ['--version', 'v0.21.0', '--repo', 'agentscm/agentscm', '--sums', sumsPath, '--installer-sums', instSumsPath, '--out-dir', path.join(root, 'o4')]],
    ['Ruby string injection in version', ['--version', '0.21.0";system("id");//', '--repo', 'agentscm/agentscm', '--sums', sumsPath, '--installer-sums', instSumsPath, '--out-dir', path.join(root, 'o5')]],
    ['newline injection in version', ['--version', '0.21.0\nEvil: true', '--repo', 'agentscm/agentscm', '--sums', sumsPath, '--installer-sums', instSumsPath, '--out-dir', path.join(root, 'o6')]],
    ['path traversal in version', ['--version', '../0.21.0', '--repo', 'agentscm/agentscm', '--sums', sumsPath, '--installer-sums', instSumsPath, '--out-dir', path.join(root, 'o7')]],
    ['repo traversal .. segment', ['--version', version, '--repo', '../agentscm', '--sums', sumsPath, '--installer-sums', instSumsPath, '--out-dir', path.join(root, 'o8')]],
    ['repo dot segment', ['--version', version, '--repo', 'agentscm/.', '--sums', sumsPath, '--installer-sums', instSumsPath, '--out-dir', path.join(root, 'o9')]],
    ['repo with extra slash', ['--version', version, '--repo', 'agentscm/agentscm/extra', '--sums', sumsPath, '--installer-sums', instSumsPath, '--out-dir', path.join(root, 'o10')]],
    ['repo with quotes/spaces', ['--version', version, '--repo', 'agentscm/"bad repo"', '--sums', sumsPath, '--installer-sums', instSumsPath, '--out-dir', path.join(root, 'o11')]],
  ];

  for (let idx = 0; idx < cases.length; idx += 1) {
    const [label, argv] = cases[idx];
    const outIdx = argv.indexOf('--out-dir');
    const outDir = outIdx >= 0 ? argv[outIdx + 1] : path.join(root, `unused-${idx}`);
    const res = runRenderer(root, argv);
    assert.notEqual(res.status, 0, `expected non-zero exit for ${label}`);
    assert.equal(fs.existsSync(outDir), false, `expected zero files/dirs created for ${label}`);
  }
});

test('render-package-manifests fails closed and writes zero partial files on malformed or incomplete checksums', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'agentscm-render-manifests-badsums-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));

  const version = '0.21.0';
  const validCli = formatSums(CLI_DIGESTS);
  const validInst = formatSums(makeInstallerDigests(version));

  const missingLinuxArm = { ...CLI_DIGESTS };
  delete missingLinuxArm['agentscm-aarch64-unknown-linux-musl'];

  const missingMsi = makeInstallerDigests(version);
  delete missingMsi[`AgentSCM-${version}-windows-x86_64.msi`];

  const wrongVersionInst = {
    ...makeInstallerDigests(version),
    'AgentSCM-0.20.9-macos-arm64.dmg': '99'.repeat(32),
  };

  const unexpectedFormatInst = {
    ...makeInstallerDigests(version),
    [`AgentSCM-${version}-macos-universal.dmg`]: '88'.repeat(32),
  };

  const cases = [
    ['empty SHA256SUMS', '', validInst, /size 0 outside/],
    ['oversized SHA256SUMS', 'a'.repeat(65 * 1024), validInst, /outside 1\.\.=65536/],
    ['single-space separator in SHA256SUMS', `${'11'.repeat(32)} agentscm-aarch64-apple-darwin\n`, validInst, /malformed line/],
    ['uppercase hex in SHA256SUMS', validCli.toUpperCase(), validInst, /malformed line/],
    ['installer asset leaked into SHA256SUMS', `${validCli}${'aa'.repeat(32)}  AgentSCM-0.21.0-macos-arm64.dmg\n`, validInst, /malformed line/],
    ['duplicate CLI target in SHA256SUMS', `${validCli}${'11'.repeat(32)}  agentscm-aarch64-apple-darwin\n`, validInst, /duplicate asset/],
    ['missing required CLI target in SHA256SUMS', formatSums(missingLinuxArm), validInst, /missing required CLI target/],
    ['empty INSTALLER_SHA256SUMS', validCli, '', /size 0 outside/],
    ['CLI binary leaked into INSTALLER_SHA256SUMS', validCli, `${validInst}${'11'.repeat(32)}  agentscm-aarch64-apple-darwin\n`, /malformed line/],
    ['duplicate installer asset in INSTALLER_SHA256SUMS', validCli, `${validInst}${'aa'.repeat(32)}  AgentSCM-0.21.0-macos-arm64.dmg\n`, /duplicate asset/],
    ['missing Windows MSI in INSTALLER_SHA256SUMS', validCli, formatSums(missingMsi), /missing required installer/],
    ['mismatched version asset in INSTALLER_SHA256SUMS', validCli, formatSums(wrongVersionInst), /unexpected installer asset/],
    ['unexpected asset format in INSTALLER_SHA256SUMS', validCli, formatSums(unexpectedFormatInst), /unexpected installer asset/],
  ];

  for (let idx = 0; idx < cases.length; idx += 1) {
    const [label, cliBody, instBody, errRe] = cases[idx];
    const sumsPath = path.join(root, `cli-${idx}.sums`);
    const instPath = path.join(root, `inst-${idx}.sums`);
    const outDir = path.join(root, `out-${idx}`);
    fs.writeFileSync(sumsPath, cliBody);
    fs.writeFileSync(instPath, instBody);

    const res = runRenderer(root, [
      '--version', version,
      '--repo', 'agentscm/agentscm',
      '--sums', sumsPath,
      '--installer-sums', instPath,
      '--out-dir', outDir,
    ]);
    assert.notEqual(res.status, 0, `expected failure for ${label}`);
    assert.match(res.stderr, errRe, `unexpected error message for ${label}: ${res.stderr}`);
    assert.equal(fs.existsSync(outDir), false, `outDir must not be created on failure (${label})`);
  }
});
