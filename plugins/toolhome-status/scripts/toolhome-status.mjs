#!/usr/bin/env node
/**
 * ToolHome health for Grok.
 *
 * Default mode renders one status-line row:
 *   ToolHome │ upstream 17/18 │ local 6/7 │ cloudflare:unreachable
 *
 * `--json` is the SessionStart hook mode: it prints a `systemMessage` only when
 * something is not ready, so a healthy start stays silent.
 *
 * The control API is read through the `toolhome` CLI (the same saved login the
 * user already has). Results are cached for 20 seconds so a busy turn or a
 * refresh timer never turns into a request storm.
 */
import { execFileSync } from 'node:child_process';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';

const JSON_MODE = process.argv.includes('--json');
const TTL_MS = 20_000;
const cacheDir = join(homedir(), '.cache', 'toolhome-status');
const cacheFile = join(cacheDir, 'status.json');

function toolhome(args) {
  // The CLI prefers TOOLHOME_URL over the saved login. A long-lived window
  // started before a URL change still carries the old value, so let the saved
  // login (config.json) decide instead of inheriting the stale env.
  const env = { ...process.env };
  delete env.TOOLHOME_URL;
  delete env.TOOLHOME_CONTROL_KEY;
  return execFileSync('toolhome', args, {
    encoding: 'utf8',
    timeout: 6_000,
    stdio: ['ignore', 'pipe', 'ignore'],
    env,
  });
}

function cached() {
  try {
    const value = JSON.parse(readFileSync(cacheFile, 'utf8'));
    if (Date.now() - value.at < TTL_MS) return value.data;
  } catch {
    // No cache, or the cache is unreadable.
  }
  return null;
}

function remember(data) {
  try {
    mkdirSync(cacheDir, { recursive: true });
    writeFileSync(cacheFile, JSON.stringify({ at: Date.now(), data }));
  } catch {
    // A read-only home must not break the row.
  }
}

function collect() {
  const hit = cached();
  if (hit !== null) return hit;

  let error = null;
  let servers = [];
  let nodes = [];
  let hostKnown = false;
  try {
    servers = JSON.parse(toolhome(['server', 'list', '--output', 'json']));
    hostKnown = true;
  } catch (failure) {
    error = failure?.code === 'ENOENT' ? 'missing' : 'unreachable';
  }
  try {
    nodes = JSON.parse(toolhome(['node', 'status', '--output', 'json'])).servers ?? [];
  } catch {
    // Local mirror unavailable: the host section still renders.
  }

  const host = servers.filter((server) => server.enabled && server.kind !== 'node');
  // The node mirror is a local cache and keeps a server after it is disabled on
  // the host. Trust the host's enabled set so a server turned off in the web
  // drops out of the row immediately instead of lingering as `slug:unreachable`.
  const enabledSlugs = hostKnown
    ? new Set(servers.filter((server) => server.enabled).map((server) => server.slug))
    : null;
  const node = nodes.filter(
    (server) =>
      server.status !== 'disabled' && (enabledSlugs === null || enabledSlugs.has(server.slug)),
  );
  const data = {
    error,
    host: {
      ready: host.filter((server) => server.runtime?.status === 'ready').length,
      total: host.length,
      issues: host
        .filter((server) => server.runtime?.status !== 'ready')
        .map((server) => `${server.slug}:${server.runtime?.status ?? 'unknown'}`),
    },
    node: {
      ready: node.filter((server) => server.status === 'ready').length,
      total: node.length,
      issues: node
        .filter((server) => server.status !== 'ready')
        .map((server) => `${server.slug}:${server.status ?? 'unknown'}`),
    },
  };
  remember(data);
  return data;
}

const paint = (code, text) => `\x1b[${code}m${text}\x1b[0m`;

function row(data) {
  if (data.error === 'missing') return paint(31, 'ToolHome ? CLI missing');
  if (data.error !== null) return paint(31, 'ToolHome ✗ offline');
  const issues = [...data.host.issues, ...data.node.issues];
  const parts = [paint(36, 'ToolHome')];
  parts.push(paint(issues.length === 0 ? 32 : 33, `upstream ${data.host.ready}/${data.host.total}`));
  if (data.node.total > 0) {
    parts.push(paint(data.node.issues.length === 0 ? 32 : 33, `local ${data.node.ready}/${data.node.total}`));
  }
  if (issues.length > 0) parts.push(paint(33, issues.slice(0, 2).join(' ')));
  return parts.join(' │ ');
}

if (JSON_MODE) {
  const data = collect();
  const issues = [...(data.error === null ? [] : ['toolhome:offline']), ...data.host.issues, ...data.node.issues];
  if (issues.length > 0) {
    const summary = data.error === null
      ? `${data.host.ready}/${data.host.total} upstream ready, ${data.node.ready}/${data.node.total} local ready — ${issues.slice(0, 4).join(', ')}`
      : data.error === 'missing'
        ? 'toolhome CLI not found on PATH'
        : 'ToolHome control API unreachable';
    process.stdout.write(`${JSON.stringify({ systemMessage: `ToolHome: ${summary}` })}\n`);
  }
  process.exit(0);
}

// Drain the pager's JSON payload so its pipe closes. A terminal (manual run)
// is left alone instead of blocking on stdin.
if (!process.stdin.isTTY) {
  try {
    readFileSync(0, 'utf8');
  } catch {
    // The row still renders without the payload.
  }
}
process.stdout.write(`${row(collect())}\n`);