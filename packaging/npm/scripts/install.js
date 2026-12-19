#!/usr/bin/env node
/**
 * Post-install script for the stout npm package.
 *
 * Platform detection, download, checksum verification, and extraction are
 * handled by the shared packaging/common/fetch-binary.sh script.
 */

const { execFileSync, execSync } = require('child_process');
const fs = require('fs');
const path = require('path');

const INSTALLED_BINARY_NAME = 'stout-bin';

function main() {
  console.log('Installing stout...');

  try {
    const packageJson = require('../package.json');
    const version = `v${packageJson.version}`;
    const binDir = path.join(__dirname, '..', 'bin');
    fs.mkdirSync(binDir, { recursive: true });

    const binaryPath = path.join(binDir, INSTALLED_BINARY_NAME);
    const script = path.join(__dirname, '..', 'fetch-binary.sh');

    execFileSync('sh', [script, binaryPath, version], { stdio: 'inherit' });
    fs.chmodSync(binaryPath, 0o755);

    console.log(`stout installed successfully to ${binaryPath}`);

    try {
      const versionOutput = execSync(`"${binaryPath}" --version`, { encoding: 'utf8' });
      console.log(`Installed: ${versionOutput.trim()}`);
    } catch (e) {
      // Binary may not run on all systems (e.g. missing glibc).
      console.log('Binary installed. Run "stout --version" to verify.');
    }
  } catch (error) {
    console.error('Installation failed:', error.message);
    console.error('You can install stout manually from: https://github.com/neul-labs/stout/releases');
    process.exit(1);
  }
}

main();
