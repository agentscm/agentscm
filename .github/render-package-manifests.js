'use strict';
// Deterministically render Homebrew (Cask + Formula) and Winget 1.6.0 manifests
// from verified SHA256SUMS (thin CLI) and INSTALLER_SHA256SUMS (.dmg/.pkg/.msi).
const fs = require('node:fs');
const path = require('node:path');
const { parseArgs: utilParseArgs } = require('node:util');

const MAX_SUMS_BYTES = 64 * 1024;
const VERSION_RE = /^([0-9]+\.[0-9]+\.[0-9]+)(?:-[0-9A-Za-z.-]+)?$/;
const REPO_RE = /^([A-Za-z0-9._-]+)\/([A-Za-z0-9._-]+)$/;
const CLI_SUM_LINE_RE = /^([0-9a-f]{64})  (agentscm-[a-z0-9_-]+(?:\.exe)?)$/;
const INSTALLER_SUM_LINE_RE = /^([0-9a-f]{64})  (AgentSCM-[0-9A-Za-z._-]+\.(?:dmg|pkg|msi))$/;

const PACKAGE_DESC = 'Coordinate coding agents across worktrees and sessions';
const PACKAGE_LICENSE = 'SEE LICENSE IN LICENSE';
const WINGET_PACKAGE_ID = 'AgentSCM.AgentSCM';
const WINGET_UPGRADE_CODE = '{32D6BA30-FF27-464B-A096-F8DE5D238C22}';

const REQUIRED_CLI_ASSETS = [
  'agentscm-aarch64-apple-darwin',
  'agentscm-x86_64-apple-darwin',
  'agentscm-aarch64-unknown-linux-musl',
  'agentscm-x86_64-unknown-linux-musl',
];

function parseArgs(argv) {
  const { values } = utilParseArgs({
    args: argv,
    strict: true,
    allowPositionals: false,
    options: {
      version: { type: 'string', multiple: true },
      repo: { type: 'string', multiple: true },
      sums: { type: 'string', multiple: true },
      'installer-sums': { type: 'string', multiple: true },
      'out-dir': { type: 'string', multiple: true },
    },
  });
  const pick = (opt) => {
    const list = values[opt];
    if (!list || list.length === 0) {
      throw new Error(`missing required option: --${opt}`);
    }
    if (list.length > 1) {
      throw new Error(`duplicate option: --${opt}`);
    }
    if (list[0] === '' || list[0].startsWith('--')) {
      throw new Error(`missing value for --${opt}`);
    }
    return list[0];
  };
  return {
    version: pick('version'),
    repo: pick('repo'),
    sums: pick('sums'),
    installerSums: pick('installer-sums'),
    outDir: pick('out-dir'),
  };
}

function validateVersion(version) {
  if (typeof version !== 'string' || /[\r\n]/.test(version)) {
    throw new Error(`invalid --version: ${JSON.stringify(version)}`);
  }
  const match = VERSION_RE.exec(version);
  if (!match) {
    throw new Error(`invalid --version (expected strict SemVer without v prefix): ${JSON.stringify(version)}`);
  }
  return { version, coreVersion: match[1] };
}

function validateRepo(repo) {
  if (typeof repo !== 'string' || /[\r\n]/.test(repo)) {
    throw new Error(`invalid --repo: ${JSON.stringify(repo)}`);
  }
  const match = REPO_RE.exec(repo);
  if (!match) {
    throw new Error(`invalid --repo (expected owner/name): ${JSON.stringify(repo)}`);
  }
  const [, owner, name] = match;
  if (owner === '.' || owner === '..' || name === '.' || name === '..') {
    throw new Error(`invalid --repo segment in ${JSON.stringify(repo)}`);
  }
  return repo;
}

function parseChecksumFile(filePath, lineRe, label) {
  const bytes = fs.readFileSync(filePath);
  if (bytes.length === 0 || bytes.length > MAX_SUMS_BYTES) {
    throw new Error(`${label} (${filePath}) size ${bytes.length} outside 1..=${MAX_SUMS_BYTES}`);
  }
  if (bytes.includes(0)) {
    throw new Error(`${label} (${filePath}) contains NUL byte`);
  }
  const text = bytes.toString('utf8');
  const lines = text.split(/\r?\n/);
  const digests = new Map();
  let count = 0;

  for (let idx = 0; idx < lines.length; idx += 1) {
    const line = lines[idx];
    if (line.length === 0) {
      continue;
    }
    const match = lineRe.exec(line);
    if (!match) {
      throw new Error(`malformed line ${idx + 1} in ${label}: ${JSON.stringify(line)}`);
    }
    const [, sha256, asset] = match;
    if (digests.has(asset)) {
      throw new Error(`duplicate asset ${JSON.stringify(asset)} in ${label}`);
    }
    digests.set(asset, sha256);
    count += 1;
  }

  if (count === 0) {
    throw new Error(`${label} (${filePath}) contains no checksum entries`);
  }
  return digests;
}

function expectedInstallerAssets(version) {
  return {
    macosArmDmg: `AgentSCM-${version}-macos-arm64.dmg`,
    macosIntelDmg: `AgentSCM-${version}-macos-x86_64.dmg`,
    macosArmPkg: `AgentSCM-${version}-macos-arm64.pkg`,
    macosIntelPkg: `AgentSCM-${version}-macos-x86_64.pkg`,
    windowsX64Msi: `AgentSCM-${version}-windows-x86_64.msi`,
  };
}

function renderHomebrewCask({ version, repo, macosArmDmgSha, macosIntelDmgSha }) {
  return [
    'cask "agentscm" do',
    `  version "${version}"`,
    '',
    '  on_arm do',
    `    sha256 "${macosArmDmgSha}"`,
    `    url "https://github.com/${repo}/releases/download/v#{version}/AgentSCM-#{version}-macos-arm64.dmg"`,
    '  end',
    '  on_intel do',
    `    sha256 "${macosIntelDmgSha}"`,
    `    url "https://github.com/${repo}/releases/download/v#{version}/AgentSCM-#{version}-macos-x86_64.dmg"`,
    '  end',
    '',
    '  name "AgentSCM"',
    `  desc "${PACKAGE_DESC}"`,
    '  homepage "https://agentscm.ai"',
    '',
    '  depends_on macos: ">= :ventura"',
    '',
    '  app "AgentSCM.app"',
    '  binary "#{appdir}/AgentSCM.app/Contents/MacOS/agentscm"',
    '',
    '  uninstall quit: "dev.agentscm.sentinel"',
    '',
    '  zap trash: [',
    '    "~/Library/Caches/dev.agentscm.sentinel",',
    '    "~/Library/Preferences/dev.agentscm.sentinel.plist",',
    '  ]',
    'end',
    '',
  ].join('\n');
}

function renderHomebrewFormula({
  version,
  repo,
  darwinArmSha,
  darwinIntelSha,
  linuxArmSha,
  linuxIntelSha,
}) {
  const base = `https://github.com/${repo}/releases/download/v${version}`;
  return [
    'class Agentscm < Formula',
    `  desc "${PACKAGE_DESC}"`,
    '  homepage "https://agentscm.ai"',
    `  version "${version}"`,
    '  license :cannot_represent',
    '',
    '  on_macos do',
    '    on_arm do',
    `      url "${base}/agentscm-aarch64-apple-darwin"`,
    `      sha256 "${darwinArmSha}"`,
    '    end',
    '    on_intel do',
    `      url "${base}/agentscm-x86_64-apple-darwin"`,
    `      sha256 "${darwinIntelSha}"`,
    '    end',
    '  end',
    '',
    '  on_linux do',
    '    on_arm do',
    `      url "${base}/agentscm-aarch64-unknown-linux-musl"`,
    `      sha256 "${linuxArmSha}"`,
    '    end',
    '    on_intel do',
    `      url "${base}/agentscm-x86_64-unknown-linux-musl"`,
    `      sha256 "${linuxIntelSha}"`,
    '    end',
    '  end',
    '',
    '  def install',
    '    if OS.mac?',
    '      if Hardware::CPU.arm?',
    '        bin.install "agentscm-aarch64-apple-darwin" => "agentscm"',
    '      else',
    '        bin.install "agentscm-x86_64-apple-darwin" => "agentscm"',
    '      end',
    '    elsif Hardware::CPU.arm?',
    '      bin.install "agentscm-aarch64-unknown-linux-musl" => "agentscm"',
    '    else',
    '      bin.install "agentscm-x86_64-unknown-linux-musl" => "agentscm"',
    '    end',
    '  end',
    '',
    '  test do',
    '    assert_match version.to_s, shell_output("#{bin}/agentscm --version")',
    '  end',
    'end',
    '',
  ].join('\n');
}

function renderWingetVersion({ version }) {
  return [
    '# yaml-language-server: $schema=https://aka.ms/winget-manifest.version.1.6.0.schema.json',
    '',
    `PackageIdentifier: ${WINGET_PACKAGE_ID}`,
    `PackageVersion: ${version}`,
    'DefaultLocale: en-US',
    'ManifestType: version',
    'ManifestVersion: 1.6.0',
    '',
  ].join('\n');
}

function renderWingetInstaller({ version, coreVersion, repo, msiAsset, msiShaUpper }) {
  return [
    '# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer.1.6.0.schema.json',
    '',
    `PackageIdentifier: ${WINGET_PACKAGE_ID}`,
    `PackageVersion: ${version}`,
    'InstallerLocale: en-US',
    'InstallerType: wix',
    'Scope: machine',
    'UpgradeBehavior: install',
    'Commands:',
    '  - agentscm',
    'Protocols:',
    '  - agentscm',
    'AppsAndFeaturesEntries:',
    '  - DisplayName: AgentSCM',
    '    Publisher: AgentSCM',
    `    DisplayVersion: ${coreVersion}`,
    `    UpgradeCode: '${WINGET_UPGRADE_CODE}'`,
    'Installers:',
    '  - Architecture: x64',
    `    InstallerUrl: https://github.com/${repo}/releases/download/v${version}/${msiAsset}`,
    `    InstallerSha256: ${msiShaUpper}`,
    'ManifestType: installer',
    'ManifestVersion: 1.6.0',
    '',
  ].join('\n');
}

function renderWingetLocale({ version, repo }) {
  return [
    '# yaml-language-server: $schema=https://aka.ms/winget-manifest.defaultLocale.1.6.0.schema.json',
    '',
    `PackageIdentifier: ${WINGET_PACKAGE_ID}`,
    `PackageVersion: ${version}`,
    'PackageLocale: en-US',
    'Publisher: AgentSCM',
    'PublisherUrl: https://agentscm.ai',
    'PackageName: AgentSCM',
    'PackageUrl: https://agentscm.ai',
    `License: ${PACKAGE_LICENSE}`,
    `LicenseUrl: https://github.com/${repo}/blob/v${version}/LICENSE`,
    `ShortDescription: ${PACKAGE_DESC}.`,
    'ManifestType: defaultLocale',
    'ManifestVersion: 1.6.0',
    '',
  ].join('\n');
}

function buildManifestFiles({ version: rawVersion, repo: rawRepo, sums, installerSums }) {
  const { version, coreVersion } = validateVersion(rawVersion);
  const repo = validateRepo(rawRepo);

  const cliSums = parseChecksumFile(sums, CLI_SUM_LINE_RE, 'SHA256SUMS');
  for (const requiredCli of REQUIRED_CLI_ASSETS) {
    if (!cliSums.has(requiredCli)) {
      throw new Error(`SHA256SUMS missing required CLI target ${JSON.stringify(requiredCli)}`);
    }
  }

  const instSums = parseChecksumFile(installerSums, INSTALLER_SUM_LINE_RE, 'INSTALLER_SHA256SUMS');
  const expectedInstallers = expectedInstallerAssets(version);
  const allowedInstallers = new Set(Object.values(expectedInstallers));

  for (const asset of instSums.keys()) {
    if (!allowedInstallers.has(asset)) {
      throw new Error(
        `unexpected installer asset ${JSON.stringify(asset)} in INSTALLER_SHA256SUMS for version ${version}`,
      );
    }
  }
  for (const requiredInst of allowedInstallers) {
    if (!instSums.has(requiredInst)) {
      throw new Error(`INSTALLER_SHA256SUMS missing required installer ${JSON.stringify(requiredInst)}`);
    }
  }

  const msiShaUpper = instSums.get(expectedInstallers.windowsX64Msi).toUpperCase();

  return new Map([
    [
      path.join('homebrew', 'Casks', 'agentscm.rb'),
      renderHomebrewCask({
        version,
        repo,
        macosArmDmgSha: instSums.get(expectedInstallers.macosArmDmg),
        macosIntelDmgSha: instSums.get(expectedInstallers.macosIntelDmg),
      }),
    ],
    [
      path.join('homebrew', 'Formula', 'agentscm.rb'),
      renderHomebrewFormula({
        version,
        repo,
        darwinArmSha: cliSums.get('agentscm-aarch64-apple-darwin'),
        darwinIntelSha: cliSums.get('agentscm-x86_64-apple-darwin'),
        linuxArmSha: cliSums.get('agentscm-aarch64-unknown-linux-musl'),
        linuxIntelSha: cliSums.get('agentscm-x86_64-unknown-linux-musl'),
      }),
    ],
    [
      path.join('winget', `${WINGET_PACKAGE_ID}.yaml`),
      renderWingetVersion({ version }),
    ],
    [
      path.join('winget', `${WINGET_PACKAGE_ID}.installer.yaml`),
      renderWingetInstaller({
        version,
        coreVersion,
        repo,
        msiAsset: expectedInstallers.windowsX64Msi,
        msiShaUpper,
      }),
    ],
    [
      path.join('winget', `${WINGET_PACKAGE_ID}.locale.en-US.yaml`),
      renderWingetLocale({ version, repo }),
    ],
  ]);
}

function main() {
  const args = parseArgs(process.argv.slice(2));
  const files = buildManifestFiles(args);

  for (const [relPath, content] of files.entries()) {
    const fullPath = path.join(args.outDir, relPath);
    fs.mkdirSync(path.dirname(fullPath), { recursive: true });
    fs.writeFileSync(fullPath, content, 'utf8');
  }
}

if (require.main === module) {
  main();
}

module.exports = {
  WINGET_UPGRADE_CODE,
  buildManifestFiles,
  parseArgs,
};
