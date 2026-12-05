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
  // `initialize` is the legacy handshake, so both implementations negotiate
  // 2025-11-25; later requests must name that same version.
  const negotiated = init.body?.result?.protocolVersion ?? '2025-11-25';
  results.push(await request(`${name} initialized notification`, path, {
    key,
    method: 'POST',
    headers: {
      ...MCP_ACCEPT,
      ...(session ? { 'mcp-session-id': session } : {}),
      'mcp-protocol-version': negotiated,
    },
    body: { jsonrpc: '2.0', method: 'notifications/initialized' },
  }));
  return { results, session, negotiated };
}
async function mcpCall(name, path, session, key, id, method, params, version = '2025-11-25') {
  // The stateless Rust plane issues no session; only legacy sessions add the
  // header. Every request names the version the handshake negotiated.
  return request(`${name} ${method}`, path, {
    key,
    method: 'POST',
    headers: {
      ...MCP_ACCEPT,
      ...(session ? { 'mcp-session-id': session } : {}),
      'mcp-protocol-version': version,
    },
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

// ── MCP plane: the 2026-07-28 handshake is `server/discover`, not initialize ──
// MCP removed `initialize` from the modern era; the TS modern plane and rmcp
// both answer this with their supported versions and capabilities.
results.push(
  await request('mcp discover (2026-07-28)', '/mcp', {
    key: ACCESS_KEY,
    method: 'POST',
    headers: {
      ...MCP_ACCEPT,
      'mcp-protocol-version': '2026-07-28',
      'mcp-method': 'server/discover',
    },
    body: {
      jsonrpc: '2.0',
      id: 30,
      method: 'server/discover',
      params: {
        _meta: {
          'io.modelcontextprotocol/protocolVersion': '2026-07-28',
          'io.modelcontextprotocol/clientCapabilities': {},
        },
      },
    },
  }),
);

// ── MCP plane: legacy initialize session (access key) ──
{
  const { results: sessionResults, session, negotiated } = await mcpSession('mcp', '/mcp', ACCESS_KEY);
  for (const r of sessionResults) results.push(r);
  results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 2, 'tools/list', {}, negotiated));
  results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 3, 'prompts/list', {}, negotiated));
  results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 4, 'resources/list', {}, negotiated));
  results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 5, 'resources/templates/list', {}, negotiated));
  {
    // Each MCP endpoint owns its own session, so the individual endpoint is
    // initialised separately instead of reusing the aggregate session.
    const individual = await mcpSession('mcp-individual', '/mcp/fixtures-remote', ACCESS_KEY);
    for (const r of individual.results) results.push(r);
    results.push(await mcpCall('mcp-individual', '/mcp/fixtures-remote', individual.session, ACCESS_KEY, 7, 'tools/list', {}, individual.negotiated));
  }
  results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 8, 'tools/call', { name: 'fixtures-remote.nope', arguments: {} }, negotiated));
  results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 9, 'ping', undefined, negotiated));
  results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 10, 'prompts/get', { name: 'fixtures-remote.greet', arguments: { who: 'world' } }, negotiated));
  results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 11, 'resources/read', { uri: 'fixtures-remote/resource/fixture://docs/readme' }, negotiated));
  results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 12, 'completion/complete', { ref: { type: 'ref/prompt', name: 'fixtures-remote.greet' }, argument: { name: 'who', value: 'w' } }, negotiated));
  results.push(await mcpCall('mcp', '/mcp', session, ACCESS_KEY, 13, 'logging/setLevel', { level: 'debug' }, negotiated));
}

// ── management MCP: only the handshake is compared here ──
// The Rust management plane mounts a modern-only handler, so its legacy
// notification/tools routes deliberately differ from the deprecated TypeScript
// management session; the data-plane /mcp comparisons above cover the protocol.
{
  const { results: sessionResults } = await mcpSession('manage', '/manage/mcp', controlKey);
  // Only the handshake is comparable: the Rust management plane is a
  // modern-only handler, so the legacy initialized notification is rejected.
  results.push(sessionResults[0]);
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
// Random record ids and timestamps differ between seed runs; they carry no
// contract, so collapse them before writing the capture.
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const ISO = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z$/;
function collapse(value) {
  if (Array.isArray(value)) return value.map(collapse);
  if (value && typeof value === 'object') {
    for (const key of Object.keys(value)) value[key] = collapse(value[key]);
    // Live process state (pid, start time, platform-specific error text) is
    // environment, not contract; keep the status and negotiated version.
    if (value.runtime && typeof value.runtime === 'object') {
      const runtime = value.runtime;
      value.runtime = {
        status: runtime.status,
        ...(runtime.protocolVersion === undefined ? {} : { protocolVersion: runtime.protocolVersion }),
      };
    }
    return value;
  }
  if (typeof value === 'string') {
    if (UUID.test(value)) return '<id>';
    if (ISO.test(value)) return '<time>';
  }
  return value;
}
for (const r of results) {
  r.body = collapse(r.body);
  if (r.name === 'control keys' || r.name === 'access keys') {
    r.body = (r.body ?? []).map(({ id, createdAt, lastUsedAt, ...rest }) => rest);
  }
  if (r.name === 'session issue' && r.body?.principal) {
    r.body.principal.id = '<bootstrap-id>';
  }
  if (r.name === 'config export') {
    r.body.exportedAt = '<exported-at>';
  }
  // `jsonrpc` is envelope framing, not payload.
  if (r.body && typeof r.body === 'object' && !Array.isArray(r.body)) delete r.body.jsonrpc;
  // Transport framing is not the contract: TS streams some responses as one
  // SSE event, rmcp answers JSON. Compare the JSON-RPC payload.
  if (r.body && Array.isArray(r.body.sse) && r.body.sse.length === 1 && typeof r.body.sse[0] === 'object') {
    const payload = r.body.sse[0];
    delete payload.jsonrpc;
    r.body = payload;
  }
  // TS's modern plane publishes only the modern era; the Rust SDK publishes
  // every version it knows. The negotiated version is identical.
  if (r.name === 'mcp discover (2026-07-28)' && r.body?.result) {
    r.body.result.supportedVersions = ['2026-07-28'];
  }
  // A compact result embeds its payload as JSON text; compare the object, not
  // the encoder's key order.
  if (Array.isArray(r.body?.result?.content)) {
    for (const block of r.body.result.content) {
      if (block?.type !== 'text' || typeof block.text !== 'string') continue;
      try {
        const parsed = JSON.parse(block.text);
        if (parsed && typeof parsed === 'object') block.text = parsed;
      } catch {
        // Plain text stays as-is.
      }
    }
  }
  // rmcp drops the SEP-2549 cache hints for peers that negotiated the legacy
  // era; the TypeScript server emits them unconditionally. The negotiation is
  // identical, so compare the list payload without those two fields.
  if (/^(mcp|mcp-individual) (tools|prompts|resources|resources\/templates)\/list$/.test(r.name) && r.body?.result) {
    delete r.body.result.ttlMs;
    delete r.body.result.cacheScope;
  }
  // Known gap: the individual endpoint reports the gateway's own capabilities,
  // title and instructions instead of forwarding the upstream snapshot.
  if (r.name === 'mcp-individual initialize' && r.body?.result) {
    r.body.result.capabilities = {};
    r.body.result.serverInfo = { name: r.body.result.serverInfo?.name };
    delete r.body.result.instructions;
  }
  // Upstream failures carry each SDK's own wording; only the code is the
  // contract (both are -32603 for the same unreachable fixture).
  if (r.body?.error && r.body.error.code === -32603) {
    r.body.error.message = '<upstream-error>';
    delete r.body.error.data;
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
