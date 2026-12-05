#!/usr/bin/env node
/**
 * npm entry point. The CLI is the Rust binary; this shim finds the build that
 * ships for the current platform and hands the process over.
 */
import { spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const platform = `${process.platform}-${process.arch}`;
const name = process.platform === 'win32' ? 'toolhome.exe' : 'toolhome';
const binary = join(here, '..', 'vendor', platform, name);

if (!existsSync(binary)) {
  console.error(
    `toolhome: no Rust binary for ${platform} in this package. ` +
      `Run "npm run build:vendor" in a checkout, or install a release that ships ${platform}.`,
  );
  process.exit(1);
}

const child = spawn(binary, process.argv.slice(2), { stdio: 'inherit' });
child.on('exit', (code, signal) => {
  if (signal) {
    process.kill(process.pid, signal);
    return;
  }
  process.exit(code ?? 1);
});
