// Differential driver: runs a fixed request list against one ToolHome server
// and writes a normalized capture file. `run.sh` runs it against the
// TypeScript and Rust servers in turn and diffs the captures.
//
// Usage: node rust/scripts/differential/driver.mjs <base-url> <control-key> <out-file>

import { writeFileSync } from 'node:fs';
import { resolve } from 'node:path';

const base = process.argv[2]?.replace(/\/$/, '');
const controlKey = process.argv[3];
const out = resolve(process.argv[4] ?? 'capture.json');
if (!base || !controlKey) {
  console.error('usage: driver.mjs <base-url> <control-key> <out-file>');
  process.exit(2);
}

const ACCESS_KEY = 'tch_mcp_differential-access-key-000000000000000000001';

async function request(name, path, { method = 'GET', key = controlKey, body, headers = {} } = {}) {
  const init = {
    method,
    headers: {
      ...(key ? { authorization: `Bearer ${key}` } : {}),
      ...(body === undefined ? {} : { 'content-type': 'application/json' }),
      ...headers,
    },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  };
  const started = Date.now();
  let status = 0;
  let json = null;
  let sessionId = null;
  try {
    const response = await fetch(new URL(path, base), init);
    status = response.status;
    sessionId = response.headers.get('mcp-session-id');
    const text = await response.text();
    try {
      json = JSON.parse(text);
    } catch {
      // SSE framing is transport detail; compare the JSON-RPC payloads only.
      const events = text
        .split(/\r?\n/)
        .filter((line) => line.startsWith('data:'))
        .map((line) => line.slice('data:'.length).trim())
        .filter((payload) => payload.length > 0)
        .map((payload) => {
          try {
            const value = JSON.parse(payload);
            if (value && typeof value === 'object') delete value.jsonrpc;
            return value;
          } catch {
            return payload;
          }
        });
      json = events.length > 0 ? { sse: events } : { raw: text };
    }
  } catch (error) {
    status = -1;
    json = { transportError: String(error) };
  }
  return { name, path, method, status, sessionId, body: normalize(json) };
}

function normalize(value) {
  if (typeof value === 'string') {
    return value.replace(/eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*/g, '<jwt>');
  }
  if (Array.isArray(value)) return value.map(normalize);
  if (value && typeof value === 'object') {
    const out = {};
    for (const [key, child] of Object.entries(value)) {
      // Versions are compared, not masked: the Rust binary reports the same
      // product version as the TypeScript package.
      out[key] = normalize(child);
    }
    return out;
  }
  return value;
}

// ── resolve fixture ids by slug ──────────────────────────────────────────────
const servers = await request('list servers', '/api/v1/servers');
const serverList = servers.body ?? [];
const bySlug = (slug) => serverList.find((server) => server.slug === slug);
const remote = bySlug('fixtures-remote');
const home = bySlug('fixtures-home');
const node = bySlug('fixtures-node');
if (!remote || !home || !node) {
  console.error('fixture servers missing — seed first');
  process.exit(2);
}
const clis = await request('list clis', '/api/v1/clis');
const cliList = clis.body ?? [];
const hostCli = cliList.find((cli) => cli.slug === 'fixture-cli-host');
const dockerCli = cliList.find((cli) => cli.slug === 'fixture-cli-docker');
const credentials = await request('list credentials', '/api/v1/credentials');
const bearerCredential = (credentials.body ?? []).find((c) => c.name === 'Fixture Bearer Token');

const NO_KEY = null;

// ── MCP session flow helper (initialize → notifications/initialized → calls) ──
const MCP_ACCEPT = { accept: 'application/json, text/event-stream' };
async function mcpSession(name, path, key) {
  const init = await request(`${name} initialize`, path, {
    key,
    method: 'POST',
    headers: MCP_ACCEPT,
    body: { jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2026-07-28', capabilities: {}, clientInfo: { name: 'diff', version: '0' } } },
  });
  const results = [init];
  const session = init.sessionId;
  if (!session) return { results, session: null };
  results.push(await request(`${name} initialized notification`, path, {
    key,
    method: 'POST',
    headers: { ...MCP_ACCEPT, 'mcp-session-id': session, 'mcp-protocol-version': '2026-07-28' },
    body: { jsonrpc: '2.0', method: 'notifications/initialized' },
  }));
  return { results, session };
}
async function mcpCall(name, path, session, key, id, method, params) {
  return request(`${name} ${method}`, path, {
    key,
    method: 'POST',
    headers: { ...MCP_ACCEPT, 'mcp-session-id': session, 'mcp-protocol-version': '2026-07-28' },
    body: { jsonrpc: '2.0', id, method, ...(params === undefined ? {} : { params }) },
  });
}

// ── control API requests ──
const results = [
  // ── control API: metadata & discovery ──
  await request('openapi', '/api/v1/openapi.json'),
  // ── control API: servers ──
  servers,
  await request('get server (remote)', `/api/v1/servers/${remote.id}`),
  await request('get server capabilities', `/api/v1/servers/${remote.id}/capabilities`),
  await request('get server runtime', `/api/v1/servers/${remote.id}/runtime`),
  await request('get server status', `/api/v1/servers/${remote.id}/status`),
  await request('get server logs', `/api/v1/servers/${remote.id}/logs`),
  await request('get server endpoint', `/api/v1/servers/${remote.id}/endpoint`),
  await request('get server projection', `/api/v1/servers/${remote.id}/projection`),
  await request('get node server projection', `/api/v1/servers/${node.id}/projection`),
  await request('missing server 404', '/api/v1/servers/00000000-0000-0000-0000-000000000000'),
  // ── control API: clis ──
  clis,
  await request('get cli (host)', `/api/v1/clis/${hostCli.id}`),
  await request('get cli (docker)', `/api/v1/clis/${dockerCli.id}`),
  await request('missing cli 404', '/api/v1/clis/00000000-0000-0000-0000-000000000000'),
  // ── control API: credentials ──
  credentials,
  await request('get credential', `/api/v1/credentials/${bearerCredential.id}`),
  // ── control API: aggregates ──
  await request('overview', '/api/v1/overview'),
  await request('events', '/api/v1/events?limit=50'),
  await request('calls', '/api/v1/calls?limit=50'),
  await request('calls stats', '/api/v1/calls/stats'),
  await request('calls series', '/api/v1/calls/series?bucketSeconds=3600'),
  await request('diagnostics', '/api/v1/diagnostics'),
  await request('config export', '/api/v1/config/export'),
  await request('endpoints aggregate', '/api/v1/endpoints/aggregate'),
  // ── control API: market ──
  await request('market', '/api/v1/market'),
  await request('market registry', '/api/v1/market/registry?query=context7&limit=5'),
  await request('market installations', '/api/v1/market/installations'),
  await request('market updates', '/api/v1/market/updates'),
  // ── control API: keys (bootstrap key id/timestamps are boot-time volatile) ──
  await request('access keys', '/api/v1/access-keys'),
  await request('control keys', '/api/v1/control-keys'),
  // ── auth shapes ──
  await request('unauthenticated servers 401', '/api/v1/servers', { key: NO_KEY }),
  await request('control key on unknown path 404', '/api/v1/definitely-not-a-path'),
  // ── OAuth discovery ──
  await request('oauth protected resource', '/.well-known/oauth-protected-resource'),
  await request(
    'oauth protected resource (per-server)',
    '/.well-known/oauth-protected-resource/mcp/fixtures-remote',
  ),
  await request('oauth authorization server', '/.well-known/oauth-authorization-server'),
  // ── session ──
  await request('session issue', '/api/v1/session', { method: 'POST' }),
  // ── MCP plane: auth shapes (stateless, no session) ──
  await request('mcp unauthenticated 401', '/mcp', {
    key: NO_KEY,
    method: 'POST',
    headers: MCP_ACCEPT,
    body: { jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'diff', version: '0' } } },
  }),
  await request('mcp with control key 401', '/mcp', {
    key: 'tch_ctl_differential-control-key-000000000000000001',
    method: 'POST',
    headers: MCP_ACCEPT,
    body: { jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'diff', version: '0' } } },
  }),

  // ── HTTP surface: root, health, readiness and the static console ──
  await request('root', '/', { headers: { accept: 'text/html' } }),
  await request('healthz', '/healthz', { key: null }),
  await request('readyz', '/readyz', { key: null }),
  await request('console asset', '/assets/app.js', { key: null }),
  await request('console spa fallback', '/dashboard', { key: null, headers: { accept: 'text/html' } }),
  await request('console missing asset', '/assets/missing.js', { key: null }),
  await request('console reserved path', '/api/v1/missing', { key: null, headers: { accept: 'text/html' } }),

  // ── CLI data plane: status and the pre-stream validation verdicts ──
  await request('cli status', '/cli/fixture-cli-host/status'),
  await request('cli exec denied', '/cli/fixture-cli-host/exec', { method: 'POST', body: { argv: ['rm', '-rf', '/'] } }),
  await request('cli exec binding error', '/cli/fixture-cli-host/exec', { method: 'POST', body: { argv: ['version'] } }),

  // ── OAuth: authorizing a credential that is not OAuth fails identically ──
  await request('credential authorize non-oauth', `/api/v1/credentials/${bearerCredential.id}/authorize`, {
    method: 'POST',
    body: {},
  }),
];

// ── MCP plane: protocol with a real session (access key) ──
{
  const { results: sessionResults, session } = await mcpSession('mcp', '/mcp', ACCESS_KEY);
  for (const r of sessionResults) results.push(r);
  if (session) {
    results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 2, 'tools/list', {}));
    results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 3, 'prompts/list', {}));
    results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 4, 'resources/list', {}));
    results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 5, 'resources/templates/list', {}));
    results.push(await mcpCall('mcp-individual', '/mcp/fixtures-remote', session, ACCESS_KEY, 7, 'tools/list', {}));
    results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 8, 'tools/call', { name: 'fixtures-remote.nope', arguments: {} }));
    results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 9, 'ping'));
    results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 10, 'prompts/get', { name: 'fixtures-remote.greet', arguments: { who: 'world' } }));
    results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 11, 'resources/read', { uri: 'fixtures-remote/resource/fixture://docs/readme' }));
    results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 12, 'completion/complete', { ref: { type: 'ref/prompt', name: 'fixtures-remote.greet' }, argument: { name: 'who', value: 'w' } }));
    results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 13, 'logging/setLevel', { level: 'debug' }));
  }
}

// ── management MCP with a real session ──
{
  const { results: sessionResults, session } = await mcpSession('manage', '/manage/mcp', controlKey);
  for (const r of sessionResults) results.push(r);
  if (session) {
    results.push(await mcpCall('manage', '/manage/mcp', session, controlKey, 20, 'tools/list', {}));
  }
}

// ── CLI data plane: the NDJSON stream (last, so its audit rows never shift an
// earlier response) ──
results.push(
  await request('cli exec ok', '/cli/fixture-cli-echo/exec', {
    method: 'POST',
    body: { argv: ['hello'] },
  }),
);

// Volatile boot-time fields: the bootstrap control key is minted at server
// start, so its id/timestamps differ between the two instances by design.
for (const r of results) {
  if (r.name === 'control keys' || r.name === 'access keys') {
    r.body = (r.body ?? []).map(({ id, createdAt, lastUsedAt, ...rest }) => rest);
  }
  if (r.name === 'session issue' && r.body?.principal) {
    r.body.principal.id = '<bootstrap-id>';
  }
  if (r.name === 'config export') {
    r.body.exportedAt = '<exported-at>';
  }
  if (r.name === 'cli status' && r.body && typeof r.body === 'object') {
    r.body = { ...r.body, lastCheckedAt: '<checked-at>' };
  }
  if (r.name === 'cli exec ok' && typeof r.body?.raw === 'string') {
    // The exit frame carries the measured duration; nothing else varies.
    r.body.raw = r.body.raw.replace(/"durationMs":\d+/g, '"durationMs":0');
  }
}

writeFileSync(out, JSON.stringify(results, null, 2));
const failures = results.filter((r) => r.status === -1);
console.log(`captured ${results.length} requests -> ${out}${failures.length ? ` (${failures.length} transport errors)` : ''}`);
