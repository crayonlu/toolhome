#!/usr/bin/env node
/**
 * Compares the committed TypeScript CLI oracle (rust/parity/cli-inventory.json)
 * with the Rust binary's live help tree. Fails when a TS command, subcommand or
 * documented option is missing from the Rust CLI.
 */
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, '../../..');
const oracle = JSON.parse(readFileSync(resolve(root, 'rust/parity/cli-inventory.json'), 'utf8'));

const scratch = mkdtempSync(join(tmpdir(), 'toolhome-cli-parity-'));
const rustFile = join(scratch, 'rust.json');
try {
  execFileSync(
    process.execPath,
    [resolve(here, 'cli-inventory.mjs'), '--impl', 'rust', '--out', rustFile],
    { stdio: 'inherit' },
  );
  const rust = JSON.parse(readFileSync(rustFile, 'utf8'));

  const missingCommands = [];
  const missingOptions = [];
  for (const [path, entry] of Object.entries(oracle.commands)) {
    const rustEntry = rust.commands[path];
    if (rustEntry === undefined) {
      missingCommands.push(path);
      continue;
    }
    for (const option of entry.options) {
      if (!rustEntry.options.includes(option)) missingOptions.push(`${path} ${option}`);
    }
  }

  console.log(JSON.stringify({
    oraclePaths: Object.keys(oracle.commands).length,
    rustPaths: Object.keys(rust.commands).length,
    missingCommands,
    missingOptions,
  }, null, 2));

  if (missingCommands.length > 0 || missingOptions.length > 0) {
    console.error(`CLI parity failed: ${missingCommands.length} missing commands, ${missingOptions.length} missing options`);
    process.exit(1);
  }
  console.log('CLI parity: OK');
} finally {
  rmSync(scratch, { recursive: true, force: true });
}
