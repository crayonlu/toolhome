#!/usr/bin/env node
// Daily upstream-version check for the Rust Market catalog. Reads the same
// catalog the server embeds (rust/crates/market/catalog.json); no TypeScript
// build is required.
import { readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const catalog = JSON.parse(readFileSync(join(root, 'rust/crates/market/catalog.json'), 'utf8'));

function source(entry) {
  if (entry.installer?.type === 'uvx') return { registry: 'pypi', package: entry.installer.package };
  if (entry.installer?.type === 'npm') return { registry: 'npm', package: entry.installer.package };
  if (entry.kind === 'uvx' || entry.kind === 'home-uvx') return { registry: 'pypi', package: entry.package };
  if (entry.package) return { registry: 'npm', package: entry.package };
  return undefined;
}

async function inspect(entry) {
  const found = source(entry);
  if (!found || !entry.version) return { id: entry.id, status: 'unsupported', pinned: entry.version ?? null };
  const url =
    found.registry === 'npm'
      ? `https://registry.npmjs.org/${encodeURIComponent(found.package)}/latest`
      : `https://pypi.org/pypi/${encodeURIComponent(found.package)}/json`;
  try {
    const response = await fetch(url, { signal: AbortSignal.timeout(10_000) });
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    const body = await response.json();
    const latest = found.registry === 'npm' ? body.version : body.info?.version;
    if (typeof latest !== 'string' || latest === '') throw new Error('missing version');
    return { id: entry.id, status: latest === entry.version ? 'equal' : 'different', pinned: entry.version, latest, source: found };
  } catch (error) {
    return { id: entry.id, status: 'error', pinned: entry.version, source: found, error: String(error) };
  }
}

const results = await Promise.all(catalog.map(inspect));
console.log(JSON.stringify({ checkedAt: new Date().toISOString(), results }, null, 2));
if (results.some((item) => item.status === 'error')) process.exitCode = 1;
