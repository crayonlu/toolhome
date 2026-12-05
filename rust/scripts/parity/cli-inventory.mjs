#!/usr/bin/env node
/**
 * Dumps the full command/option tree of a `toolhome` CLI by walking `--help`
 * recursively. Used twice: once against the TypeScript CLI to record the
 * parity oracle, and once against the Rust binary to check the oracle.
 *
 * Usage:
 *   node cli-inventory.mjs --impl ts   --out rust/parity/cli-inventory.json
 *   node cli-inventory.mjs --impl rust --out /tmp/rust-inventory.json
 */
import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../../..');

function parseArgs(argv) {
  const result = { impl: 'rust', out: '' };
  for (let index = 0; index < argv.length; index += 1) {
    if (argv[index] === '--impl') result.impl = argv[++index];
    else if (argv[index] === '--out') result.out = argv[++index];
  }
  if (!result.out) throw new Error('--out is required');
  return result;
}

function help(impl, path) {
  const args = impl === 'ts' ? [resolve(root, 'src/cli/main.ts')] : [];
  try {
    if (impl === 'ts') {
      return execFileSync(process.execPath, ['--import', 'tsx', ...args, ...path, '--help'], {
        cwd: root,
        encoding: 'utf8',
        timeout: 15_000,
      });
    }
    return execFileSync(resolve(root, 'rust/target/release/toolhome'), [...path, '--help'], {
      encoding: 'utf8',
      timeout: 60_000,
    });
  } catch (error) {
    // Some commands print help on stdout with a non-zero exit; keep the text.
    const text = String(error.stdout ?? '');
    if (text.trim() !== '') return text;
    throw error;
  }
}

/** Long flags from the Options section, e.g. `--limit` from `--limit <n>`. */
function optionsFrom(text) {
  const lines = text.split('\n');
  const start = lines.findIndex((line) => line.trim() === 'Options:');
  if (start < 0) return [];
  const found = new Set();
  for (let index = start + 1; index < lines.length; index += 1) {
    const line = lines[index];
    if (/^\S/.test(line) && line.trim() !== '') break;
    if (!/^\s+\S/.test(line)) continue;
    const match = line.match(/^\s+(-\S, )?(--[A-Za-z0-9-]+)/);
    if (match) found.add(match[2]);
  }
  return [...found].sort();
}

/** Command names from the Commands section. */
function commandsFrom(text) {
  const lines = text.split('\n');
  const start = lines.findIndex((line) => line.trim() === 'Commands:');
  if (start < 0) return [];
  const found = [];
  for (let index = start + 1; index < lines.length; index += 1) {
    const line = lines[index];
    if (/^\S/.test(line)) break;
    // Exactly two leading spaces: continuation lines of a description are
    // indented much further and must not become phantom commands.
    const match = line.match(/^ {2}([a-z][a-z0-9-]*)(?:\s{2,}|\s+[<[]|\s*$)/);
    if (match && match[1] !== 'help') found.push(match[1]);
  }
  return [...new Set(found)];
}

function walk(impl, path, tree) {
  const text = help(impl, path);
  const key = path.join(' ') || '<root>';
  tree[key] = { options: optionsFrom(text), commands: commandsFrom(text) };
  for (const command of tree[key].commands) walk(impl, [...path, command], tree);
}

const { impl, out } = parseArgs(process.argv.slice(2));
const tree = {};
walk(impl, [], tree);
writeFileSync(out, `${JSON.stringify({ impl, commands: tree }, null, 2)}\n`);
console.log(`wrote ${out}: ${Object.keys(tree).length} command paths`);
