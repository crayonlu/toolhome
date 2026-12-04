// Differential-testing fixture: builds a production-shaped SQLite snapshot
// using the TypeScript storage layer (authoritative crypto + schema), so both
// the TypeScript and the Rust servers can open identical copies of the same
// database and their control-API/MCP responses can be diffed.
//
// The store mints ids/timestamps itself; the driver resolves records by slug,
// so the random ids do not need to be stable across seed runs.
//
// Usage: node rust/scripts/differential/seed.mjs [output-file]
// Requires the TypeScript build in dist/server (npm run build).

import { createHmac } from 'node:crypto';
import { mkdirSync, rmSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const REPO = resolve(fileURLToPath(new URL('../../..', import.meta.url)));
const DIST = join(REPO, 'dist', 'server');
const { SqliteStore } = await import(join(DIST, 'storage', 'sqlite-store.js'));
const { SecretBox } = await import(join(DIST, 'security', 'secret-box.js'));

const MASTER_KEY = 'diff-master-encryption-key-0000000000000000000001';
const ACCESS_KEY_SECRET = 'tch_mcp_differential-access-key-000000000000000000001';

const output = resolve(process.argv[2] ?? join(REPO, 'rust', 'fixtures', 'differential', 'snapshot.sqlite'));
rmSync(output, { force: true });
mkdirSync(resolve(output, '..'), { recursive: true, mode: 0o700 });

const store = new SqliteStore(output, new SecretBox(MASTER_KEY));

// ── credentials (before servers: servers.credential_id is a foreign key) ────
const bearerCredential = store.createCredential({
  name: 'Fixture Bearer Token',
  payload: { type: 'bearer', token: 'fixture-upstream-bearer-token-0001' },
});
const envCredential = store.createCredential({
  name: 'Fixture Env Credential',
  payload: { type: 'env', variables: { FIXTURE_TOKEN: 'fixture-env-secret-0001' } },
});

// ── servers ──────────────────────────────────────────────────────────────────
const remoteServer = store.createServer({
  slug: 'fixtures-remote',
  name: 'Fixture Remote Server',
  kind: 'remote',
  nodeId: null,
  transport: {
    type: 'streamable-http',
    url: 'http://127.0.0.1:39441/mcp',
    protocolMode: 'auto',
    allowSseFallback: false,
    headers: {},
  },
  credentialId: bearerCredential.id,
  enabled: true,
  settings: {
    connectTimeoutMs: 15000,
    requestTimeoutMs: 60000,
    maxTotalTimeoutMs: 600000,
    maxConcurrency: 1,
    restart: 'on-failure',
  },
});
const homeServer = store.createServer({
  slug: 'fixtures-home',
  name: 'Fixture Home Server',
  kind: 'home',
  nodeId: null,
  transport: {
    type: 'stdio',
    command: '/usr/bin/true',
    args: [],
    env: {},
    protocolMode: 'auto',
  },
  credentialId: null,
  enabled: true,
  settings: {
    connectTimeoutMs: 15000,
    requestTimeoutMs: 60000,
    maxTotalTimeoutMs: 600000,
    maxConcurrency: 1,
    restart: 'on-failure',
  },
});
const nodeServer = store.createServer({
  slug: 'fixtures-node',
  name: 'Fixture Node Server',
  kind: 'node',
  nodeId: 'laptop',
  transport: {
    type: 'stdio',
    command: '/usr/bin/true',
    args: [],
    env: {},
    protocolMode: 'auto',
  },
  credentialId: null,
  enabled: false,
  settings: {
    connectTimeoutMs: 15000,
    requestTimeoutMs: 60000,
    maxTotalTimeoutMs: 600000,
    maxConcurrency: 1,
    restart: 'on-failure',
  },
});

// ── capability snapshots ─────────────────────────────────────────────────────
const tools = [
  {
    name: 'echo',
    description: 'Echo back the input text',
    inputSchema: {
      type: 'object',
      properties: { text: { type: 'string', description: 'Text to echo' } },
      required: ['text'],
    },
  },
  {
    name: 'add',
    description: 'Add two numbers',
    inputSchema: {
      type: 'object',
      properties: { a: { type: 'number' }, b: { type: 'number' } },
      required: ['a', 'b'],
    },
  },
];
const resources = [
  { uri: 'fixture://docs/readme', name: 'Readme', mimeType: 'text/markdown' },
  { uri: 'fixture://data/sample', name: 'Sample data', mimeType: 'application/json' },
];
const resourceTemplates = [
  { uriTemplate: 'fixture://items/{id}', name: 'Item by id', mimeType: 'application/json' },
];
const prompts = [
  {
    name: 'greet',
    description: 'Greet a person',
    arguments: [{ name: 'who', description: 'Who to greet', required: true }],
  },
];
store.saveSnapshot({
  serverId: remoteServer.id,
  version: 1,
  protocolVersion: '2025-06-18',
  protocolEra: 'legacy',
  serverInfo: { name: 'fixture-remote', version: '1.0.0' },
  capabilities: {
    tools: { listChanged: false },
    resources: { subscribe: false, listChanged: false },
    prompts: { listChanged: false },
  },
  instructions: 'Fixture upstream instructions',
  tools,
  resources,
  resourceTemplates,
  prompts,
  listResults: {
    tools: { tools },
    resources: { resources },
    resourceTemplates: { resourceTemplates },
    prompts: { prompts },
  },
  fingerprint: 'fixture-fingerprint-remote-0001',
  refreshedAt: new Date().toISOString(),
});
// A minimal modern-era snapshot for the home server (exercises era handling).
store.saveSnapshot({
  serverId: homeServer.id,
  version: 1,
  protocolVersion: '2026-07-28',
  protocolEra: 'modern',
  serverInfo: { name: 'fixture-home', version: '0.9.0' },
  capabilities: { tools: { listChanged: true } },
  instructions: null,
  tools: [tools[0]],
  resources: [],
  resourceTemplates: [],
  prompts: [],
  listResults: {
    tools: { tools: [tools[0]] },
    resources: { resources: [] },
    resourceTemplates: { resourceTemplates: [] },
    prompts: { prompts: [] },
  },
  fingerprint: 'fixture-fingerprint-home-0001',
  refreshedAt: new Date().toISOString(),
});

// ── runtime states + node report ─────────────────────────────────────────────
store.saveRuntimeState({
  serverId: remoteServer.id,
  status: 'ready',
  protocolVersion: '2025-06-18',
  protocolEra: 'legacy',
  processId: null,
  restartCount: 0,
  lastSuccessAt: new Date().toISOString(),
  lastError: null,
  updatedAt: new Date().toISOString(),
});
store.saveRuntimeState({
  serverId: nodeServer.id,
  status: 'disabled',
  protocolVersion: null,
  protocolEra: null,
  processId: null,
  restartCount: 2,
  lastSuccessAt: null,
  lastError: 'node unreachable',
  updatedAt: new Date().toISOString(),
});
store.saveNodeReport({
  serverId: nodeServer.id,
  nodeId: 'laptop',
  status: 'unreachable',
  lastError: 'command not found',
  probeOk: false,
  probeDetail: 'spawn /usr/bin/true ENOENT',
  tools: null,
  reportedAt: new Date().toISOString(),
});

// ── projections ──────────────────────────────────────────────────────────────
store.setServerProjection(remoteServer.id, 'visible');
store.setServerProjection(homeServer.id, 'visible');
store.setServerProjection(nodeServer.id, 'hidden');
store.setToolProjection(remoteServer.id, 'add', 'hidden');

// ── events ───────────────────────────────────────────────────────────────────
store.appendEvent({
  level: 'info',
  type: 'server.created',
  serverId: remoteServer.id,
  message: 'Created server fixtures-remote',
  detail: { slug: 'fixtures-remote' },
});
store.appendEvent({
  level: 'warn',
  type: 'server.runtime',
  serverId: nodeServer.id,
  message: 'Node server unreachable',
  detail: { nodeId: 'laptop' },
});

// ── tool calls ───────────────────────────────────────────────────────────────
// Distinct timestamps keep `ORDER BY started_at DESC` deterministic.
const nowIso = new Date(Date.now() - 60_000).toISOString();
const earlierIso = new Date(Date.now() - 3_600_000).toISOString();
const earliestIso = new Date(Date.now() - 7_200_000).toISOString();
store.insertToolCalls([
  {
    endpointType: 'aggregate',
    principalKind: 'access_key',
    principalId: 'diff-access-key',
    serverId: remoteServer.id,
    exposedToolName: 'fixtures-remote.echo',
    upstreamToolName: 'echo',
    status: 'success',
    errorType: null,
    startedAt: earliestIso,
    completedAt: nowIso,
    durationMs: 12,
  },
  {
    endpointType: 'individual',
    principalKind: 'oauth_client',
    principalId: 'diff-oauth-subject',
    serverId: homeServer.id,
    exposedToolName: 'echo',
    upstreamToolName: 'echo',
    status: 'tool_error',
    errorType: 'upstream_timeout',
    startedAt: nowIso,
    completedAt: nowIso,
    durationMs: 60000,
  },
  {
    endpointType: 'management',
    principalKind: 'control_key',
    principalId: 'diff-control-key',
    serverId: null,
    exposedToolName: 'server_list',
    upstreamToolName: 'server_list',
    status: 'success',
    errorType: null,
    startedAt: earlierIso,
    completedAt: nowIso,
    durationMs: 3,
  },
]);

// ── access API key (deterministic digest) ────────────────────────────────────
const accessDigest = createHmac('sha256', MASTER_KEY).update(ACCESS_KEY_SECRET, 'utf8').digest('hex');
store.createApiKey({
  kind: 'access',
  name: 'Differential access key',
  prefix: ACCESS_KEY_SECRET.slice(0, 'tch_mcp_'.length + 8),
  digest: accessDigest,
  scope: null,
});

// ── CLIs ─────────────────────────────────────────────────────────────────────
store.createCli({
  slug: 'fixture-cli-host',
  name: 'Fixture CLI (host)',
  command: '/bin/echo',
  executionMode: 'host',
  entrypoint: null,
  authStrategy: 'none',
  containerVolumes: [],
  platform: null,
  allowList: { allow: [['version'], ['--help']], deny: [] },
  interactive: false,
  credentialId: envCredential.id,
  credentialBindings: { FIXTURE_TOKEN: 'FIXTURE_TOKEN' },
  probe: null,
  enabled: true,
  timeoutMs: 60000,
  maxOutputBytes: 65536,
});
store.createCli({
  slug: 'fixture-cli-echo',
  name: 'Fixture CLI (echo)',
  command: '/bin/echo',
  executionMode: 'host',
  entrypoint: null,
  authStrategy: 'none',
  containerVolumes: [],
  platform: null,
  allowList: { allow: [], deny: [] },
  interactive: false,
  credentialId: null,
  credentialBindings: {},
  probe: null,
  enabled: true,
  timeoutMs: 60000,
  maxOutputBytes: 65536,
});
store.createCli({
  slug: 'fixture-cli-docker',
  name: 'Fixture CLI (docker)',
  command: 'alpine:3.20',
  executionMode: 'docker',
  entrypoint: '/bin/sh',
  authStrategy: 'none',
  containerVolumes: [{ source: 'fixture_state_volume', target: '/state', readOnly: false }],
  platform: 'linux/amd64',
  allowList: { allow: [], deny: [] },
  interactive: false,
  credentialId: null,
  credentialBindings: {},
  probe: null,
  enabled: true,
  timeoutMs: 120000,
  maxOutputBytes: 131072,
});

// ── market installation + job + secure action ────────────────────────────────
store.createInstallation({
  source: 'curated',
  entryId: 'context7',
  entryVersion: '1.0.0',
  recipeRevision: 'r1',
  targetType: 'server',
  targetId: homeServer.id,
  credentialId: null,
});
store.createInstallJob({
  entryId: 'context7',
  requestedVersion: '1.0.0',
  idempotencyKey: 'fixture-idempotency-key-0001',
  status: 'completed',
  step: 'done',
  boundedOutput: 'installed',
  resultReference: null,
  actionId: null,
  errorCode: null,
});
store.createSecureAction({
  kind: 'market_install',
  target: 'context7',
  principalId: 'diff-control-key',
  status: 'pending',
  valuesJson: '{}',
  expiresAt: '2026-02-02T00:00:00.000Z',
  completedAt: null,
});

store.close();
console.log(`fixture written: ${output}`);
