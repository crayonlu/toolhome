import { existsSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { describe, expect, it } from 'vitest';
import { SqliteStore } from '../../src/storage/sqlite-store.js';
import { SecretBox } from '../../src/security/secret-box.js';
import type { ToolCallDraft } from '../../src/domain/models.js';

function createStore() {
  const directory = mkdtempSync(join(tmpdir(), 'toolhome-store-'));
  const databasePath = join(directory, 'test.sqlite');
  const store = new SqliteStore(
    databasePath,
    new SecretBox('store-test-master-key-0000000000000000000000001'),
  );
  const serverA = store.createServer({
    slug: 'server-a',
    name: 'Server A',
    kind: 'remote',
    nodeId: null,
    transport: {
      type: 'streamable-http',
      url: 'https://example.test/mcp',
      protocolMode: 'modern',
      allowSseFallback: false,
      headers: {},
    },
    credentialId: null,
    enabled: true,
    settings: {
      connectTimeoutMs: 15_000,
      requestTimeoutMs: 60_000,
      maxTotalTimeoutMs: 600_000,
      maxConcurrency: 1,
      restart: 'on-failure',
    },
  });
  const serverB = store.createServer({
    slug: 'server-b',
    name: 'Server B',
    kind: 'remote',
    nodeId: null,
    transport: {
      type: 'streamable-http',
      url: 'https://example.test/mcp',
      protocolMode: 'modern',
      allowSseFallback: false,
      headers: {},
    },
    credentialId: null,
    enabled: true,
    settings: {
      connectTimeoutMs: 15_000,
      requestTimeoutMs: 60_000,
      maxTotalTimeoutMs: 600_000,
      maxConcurrency: 1,
      restart: 'on-failure',
    },
  });
  return {
    store,
    serverA,
    serverB,
    directory,
    databasePath,
    close() {
      store.close();
      rmSync(directory, { recursive: true, force: true });
    },
  };
}

function draft(overrides: Partial<ToolCallDraft> = {}): ToolCallDraft {
  const now = Date.now();
  return {
    endpointType: 'aggregate',
    principalKind: 'access_key',
    principalId: 'principal-1',
    serverId: '00000000-0000-4000-8000-000000000001',
    exposedToolName: 'remote.echo',
    upstreamToolName: 'echo',
    status: 'success',
    errorType: null,
    startedAt: new Date(now - 10).toISOString(),
    completedAt: new Date(now).toISOString(),
    durationMs: 10,
    ...overrides,
  };
}

describe('legacy database rename (0.3.x → 0.4.0)', () => {
  it('migrates an existing mcp-home.sqlite database to toolhome.sqlite', () => {
    const directory = mkdtempSync(join(tmpdir(), 'toolhome-migrate-'));
    try {
      const legacyPath = join(directory, 'mcp-home.sqlite');
      const newPath = join(directory, 'toolhome.sqlite');
      const secrets = new SecretBox('store-test-master-key-0000000000000000000000001');
      const legacy = new SqliteStore(legacyPath, secrets);
      legacy.close();
      expect(existsSync(legacyPath)).toBe(true);
      expect(existsSync(newPath)).toBe(false);

      const migrated = new SqliteStore(newPath, secrets);
      migrated.close();
      expect(existsSync(legacyPath)).toBe(false);
      expect(existsSync(newPath)).toBe(true);
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });

  it('accepts a database whose master-key check still uses the legacy kind marker', () => {
    const directory = mkdtempSync(join(tmpdir(), 'toolhome-legacy-kind-'));
    try {
      const path = join(directory, 'toolhome.sqlite');
      const secrets = new SecretBox('store-test-master-key-0000000000000000000000001');
      const store = new SqliteStore(path, secrets);
      store.close();
      // Overwrite the marker with the pre-0.4.0 kind, as an upgraded database would have.
      const db = new DatabaseSync(path);
      db.prepare(
        "UPDATE metadata SET metadata_value = ? WHERE metadata_key = 'master-key-check'",
      ).run(secrets.encrypt({ kind: 'mcp-home-master-key-check', version: 1 }));
      db.close();

      const reopened = new SqliteStore(path, secrets);
      expect(reopened.listServers()).toEqual([]);
      reopened.close();
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });
});

describe('CLI schema migrations', () => {
  it('adds Hosted CLI metadata columns to an older clis table and preserves rows', () => {
    const directory = mkdtempSync(join(tmpdir(), 'toolhome-cli-schema-migrate-'));
    const path = join(directory, 'legacy.sqlite');
    const secrets = new SecretBox('store-test-master-key-0000000000000000000000001');
    const first = new SqliteStore(path, secrets);
    first.close();

    const db = new DatabaseSync(path);
    db.exec('DROP TABLE clis');
    db.exec(`
      CREATE TABLE clis (
        id TEXT PRIMARY KEY,
        slug TEXT NOT NULL UNIQUE,
        name TEXT NOT NULL,
        command TEXT NOT NULL,
        execution_mode TEXT NOT NULL CHECK (execution_mode IN ('host', 'docker')),
        allow_list_json TEXT NOT NULL,
        interactive INTEGER NOT NULL,
        credential_id TEXT,
        probe_json TEXT,
        enabled INTEGER NOT NULL,
        timeout_ms INTEGER NOT NULL,
        max_output_bytes INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
      );
      INSERT INTO clis (
        id, slug, name, command, execution_mode, allow_list_json, interactive,
        credential_id, probe_json, enabled, timeout_ms, max_output_bytes, created_at, updated_at
      ) VALUES (
        '00000000-0000-4000-8000-000000000021', 'legacy-cli', 'Legacy CLI', '/bin/echo', 'host',
        '{"allow":[["version"]],"deny":[]}', 0, NULL, NULL, 1, 60000, 65536,
        '2026-08-26T00:00:00.000Z', '2026-08-26T00:00:00.000Z'
      );
    `);
    db.close();

    const migrated = new SqliteStore(path, secrets);
    try {
      expect(migrated.getCliBySlug('legacy-cli')).toMatchObject({
        slug: 'legacy-cli',
        entrypoint: null,
        authStrategy: 'none',
        containerVolumes: [],
        platform: null,
        credentialBindings: {},
      });
      const columnsDb = new DatabaseSync(path);
      const columns = columnsDb.prepare('PRAGMA table_info(clis)').all() as { name: string }[];
      columnsDb.close();
      expect(columns.map((column) => column.name)).toEqual(
        expect.arrayContaining([
          'entrypoint',
          'auth_strategy',
          'container_volumes_json',
          'platform',
          'credential_bindings_json',
        ]),
      );
    } finally {
      migrated.close();
      rmSync(directory, { recursive: true, force: true });
    }
  });
});

describe('server placement migrations', () => {
  it('rebuilds a servers table without node placement and keeps cascading child rows', () => {
    const directory = mkdtempSync(join(tmpdir(), 'toolhome-server-schema-migrate-'));
    const path = join(directory, 'legacy.sqlite');
    const secrets = new SecretBox('store-test-master-key-0000000000000000000000001');
    const first = new SqliteStore(path, secrets);
    const legacyId = '00000000-0000-4000-8000-0000000000aa';
    first.close();

    const db = new DatabaseSync(path);
    // A raw connection has foreign keys off, so rebuilding the table here cannot
    // cascade away the child row we are about to plant.
    db.exec('DROP TABLE servers');
    db.exec(`
      CREATE TABLE servers (
        id TEXT PRIMARY KEY,
        slug TEXT NOT NULL UNIQUE,
        name TEXT NOT NULL,
        kind TEXT NOT NULL CHECK (kind IN ('remote', 'home')),
        transport_json TEXT NOT NULL,
        credential_id TEXT REFERENCES credentials(id) ON DELETE SET NULL,
        enabled INTEGER NOT NULL,
        settings_json TEXT NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
      );
      INSERT INTO servers (
        id, slug, name, kind, transport_json, credential_id, enabled, settings_json,
        created_at, updated_at
      ) VALUES (
        '${legacyId}', 'legacy-home', 'Legacy home', 'home',
        '{"type":"stdio","command":"/bin/echo","args":[],"env":{},"protocolMode":"auto"}',
        NULL, 1,
        '{"connectTimeoutMs":15000,"requestTimeoutMs":60000,"maxTotalTimeoutMs":600000,"maxConcurrency":1,"restart":"on-failure"}',
        '2026-08-26T00:00:00.000Z', '2026-08-26T00:00:00.000Z'
      );
      INSERT INTO runtime_states (
        server_id, status, protocol_version, protocol_era, process_id,
        restart_count, last_success_at, last_error, updated_at
      ) VALUES (
        '${legacyId}', 'ready', '2026-07-28', 'modern', 4242, 3,
        '2026-08-26T00:00:00.000Z', NULL, '2026-08-26T00:00:00.000Z'
      );
    `);
    db.close();

    const migrated = new SqliteStore(path, secrets);
    try {
      expect(migrated.getServer(legacyId)).toMatchObject({
        slug: 'legacy-home',
        kind: 'home',
        nodeId: null,
      });
      // The rebuild drops and recreates the parent table. Without foreign keys
      // disabled around it, ON DELETE CASCADE would have taken this row with it.
      expect(migrated.getRuntimeState(legacyId)).toMatchObject({
        status: 'ready',
        restartCount: 3,
      });

      const placed = migrated.createServer({
        slug: 'laptop-chrome',
        name: 'Local Chrome',
        kind: 'node',
        nodeId: 'laptop',
        transport: {
          type: 'stdio',
          command: 'npx',
          args: ['-y', 'chrome-devtools-mcp@1.6.0'],
          env: {},
          protocolMode: 'auto',
        },
        credentialId: null,
        enabled: true,
        settings: {
          connectTimeoutMs: 15_000,
          requestTimeoutMs: 60_000,
          maxTotalTimeoutMs: 600_000,
          maxConcurrency: 1,
          restart: 'on-failure',
        },
      });
      expect(placed).toMatchObject({ kind: 'node', nodeId: 'laptop' });
      expect(
        migrated
          .listServers()
          .map((server) => server.nodeId)
          .sort(),
      ).toEqual(['laptop', null]);
    } finally {
      migrated.close();
      rmSync(directory, { recursive: true, force: true });
    }
  });

  it('rejects a node server without a nodeId and a nodeId on another placement', () => {
    const { store, serverA, close } = createStore();
    try {
      const base = {
        name: 'Local Chrome',
        transport: {
          type: 'stdio' as const,
          command: 'npx',
          args: ['-y', 'chrome-devtools-mcp@1.6.0'],
          env: {},
          protocolMode: 'auto' as const,
        },
        credentialId: null,
        enabled: true,
        settings: {
          connectTimeoutMs: 15_000,
          requestTimeoutMs: 60_000,
          maxTotalTimeoutMs: 600_000,
          maxConcurrency: 1,
          restart: 'on-failure' as const,
        },
      };
      expect(() =>
        store.createServer({ ...base, slug: 'no-node', kind: 'node', nodeId: null }),
      ).toThrow(/nodeId/);
      expect(() =>
        store.createServer({ ...base, slug: 'wrong-kind', kind: 'home', nodeId: 'laptop' }),
      ).toThrow(/only allowed for node servers/);
      expect(() =>
        store.createServer({
          ...base,
          slug: 'node-remote-transport',
          kind: 'node',
          nodeId: 'laptop',
          transport: {
            type: 'streamable-http',
            url: 'https://example.test/mcp',
            protocolMode: 'modern',
            allowSseFallback: false,
            headers: {},
          },
        }),
      ).toThrow(/does not match server kind/);

      // Adding a nodeId to an existing home server is not a placement change.
      expect(() => store.updateServer(serverA.id, { nodeId: 'laptop' })).toThrow(
        /only allowed for node servers/,
      );
    } finally {
      close();
    }
  });
});

describe('market installation migrations', () => {
  it('migrates legacy market server_id rows into polymorphic targets', () => {
    const directory = mkdtempSync(join(tmpdir(), 'toolhome-installation-migrate-'));
    const path = join(directory, 'legacy.sqlite');
    const secrets = new SecretBox('store-test-master-key-0000000000000000000000001');
    const first = new SqliteStore(path, secrets);
    first.close();
    const db = new DatabaseSync(path);
    db.exec('DROP TABLE market_installations');
    db.exec(`CREATE TABLE market_installations (
      id TEXT PRIMARY KEY,
      source TEXT NOT NULL CHECK (source IN ('curated', 'registry')),
      entry_id TEXT NOT NULL,
      entry_version TEXT NOT NULL,
      recipe_revision TEXT NOT NULL,
      server_id TEXT NOT NULL,
      credential_id TEXT,
      installed_at TEXT NOT NULL
    )`);
    db.prepare('INSERT INTO market_installations VALUES (?, ?, ?, ?, ?, ?, ?, ?)').run(
      '00000000-0000-4000-8000-000000000010',
      'curated',
      'legacy-entry',
      '1.0.0',
      'recipe',
      '00000000-0000-4000-8000-000000000011',
      null,
      new Date().toISOString(),
    );
    db.close();

    const migrated = new SqliteStore(path, secrets);
    try {
      expect(migrated.listInstallations()).toMatchObject([
        {
          entryId: 'legacy-entry',
          targetType: 'server',
          targetId: '00000000-0000-4000-8000-000000000011',
        },
      ]);
    } finally {
      migrated.close();
      rmSync(directory, { recursive: true, force: true });
    }
  });
});

describe('secure action store', () => {
  it('consumes a pending action with a conditional one-time update', () => {
    const { store, close } = createStore();
    try {
      const action = store.createSecureAction({
        kind: 'market_install',
        target: 'job-1',
        principalId: 'principal-1',
        status: 'pending',
        valuesJson: '{}',
        expiresAt: new Date(Date.now() + 60_000).toISOString(),
        completedAt: null,
      });
      const completedAt = new Date().toISOString();
      expect(
        store.completeSecureAction(action.id, JSON.stringify({ TOKEN: 'first' }), completedAt),
      ).toMatchObject({
        id: action.id,
        status: 'completed',
        valuesJson: JSON.stringify({ TOKEN: 'first' }),
        completedAt,
      });
      expect(() =>
        store.completeSecureAction(action.id, JSON.stringify({ TOKEN: 'second' }), completedAt),
      ).toThrow('already used');
    } finally {
      close();
    }
  });
});

describe('tool visibility projection store', () => {
  it('defaults to visible, supports per-tool overrides and inherit removal', () => {
    const { store, serverA, close } = createStore();
    try {
      const id = serverA.id;
      expect(store.getServerProjection(id)).toBeNull();
      expect(store.getProjectionIndex().has(id)).toBe(false);

      store.setServerProjection(id, 'hidden');
      expect(store.getServerProjection(id)?.defaultVisibility).toBe('hidden');

      store.setToolProjection(id, 'echo', 'visible');
      store.setToolProjection(id, 'slow', 'hidden');
      const index = store.getProjectionIndex().get(id);
      expect(index?.defaultVisibility).toBe('hidden');
      expect(index?.overrides.get('echo')).toBe('visible');
      expect(index?.overrides.get('slow')).toBe('hidden');

      // inherit removes the override row entirely
      store.setToolProjection(id, 'echo', 'inherit');
      const after = store.getProjectionIndex().get(id);
      expect(after?.overrides.has('echo')).toBe(false);

      const projections = store.listToolProjections(id);
      expect(projections.map((entry) => entry.upstreamToolName)).toEqual(['slow']);
    } finally {
      close();
    }
  });

  it('serves a shared index until a projection write, then rebuilds it', () => {
    const { store, serverA, close } = createStore();
    try {
      const id = serverA.id;
      store.setServerProjection(id, 'hidden');
      const first = store.getProjectionIndex();
      // Identity, not equality: rebuilding per read was the measured cost.
      expect(store.getProjectionIndex()).toBe(first);
      expect(first.get(id)?.defaultVisibility).toBe('hidden');

      store.setToolProjection(id, 'echo', 'visible');
      const rebuilt = store.getProjectionIndex();
      expect(rebuilt).not.toBe(first);
      expect(rebuilt.get(id)?.overrides.get('echo')).toBe('visible');

      // Deleting the server cascades the projection rows away with it.
      store.deleteServer(id);
      expect(store.getProjectionIndex().has(id)).toBe(false);
    } finally {
      close();
    }
  });
});

describe('tool call store', () => {
  it('inserts, filters, counts and aggregates tool calls', () => {
    const { store, serverA, serverB, close } = createStore();
    try {
      store.insertToolCalls([
        draft({ serverId: serverA.id, status: 'success', durationMs: 20 }),
        draft({
          endpointType: 'individual',
          serverId: serverB.id,
          exposedToolName: 'echo',
          upstreamToolName: 'echo',
          status: 'success',
          durationMs: 40,
        }),
        draft({
          serverId: serverA.id,
          status: 'timeout',
          errorType: 'REQUEST_TIMEOUT',
          durationMs: 100,
        }),
      ]);

      const all = store.listToolCalls({ limit: 50, offset: 0 });
      expect(all).toHaveLength(3);
      expect(store.countToolCalls({ limit: 50, offset: 0 })).toBe(3);

      const server1 = store.listToolCalls({ limit: 50, offset: 0, serverId: serverA.id });
      expect(server1).toHaveLength(2);

      const stats = store.toolCallStats({});
      expect(stats.total).toBe(3);
      expect(stats.success).toBe(2);
      expect(stats.error).toBe(1);
      expect(stats.avgDurationMs).toBe(53);
      expect(stats.topTools[0]?.tool).toBe('echo');
      expect(stats.topFailing[0]?.tool).toBe('echo');
      expect(stats.topFailing[0]?.errorType).toBe('REQUEST_TIMEOUT');
    } finally {
      close();
    }
  });

  it('buckets tool calls over time for charts', () => {
    const { store, serverA, close } = createStore();
    try {
      const hour = 3_600_000;
      const now = Date.now();
      const base = now - (now % hour);
      store.insertToolCalls([
        draft({ serverId: serverA.id, startedAt: new Date(base).toISOString(), status: 'success' }),
        draft({
          serverId: serverA.id,
          startedAt: new Date(base + 60_000).toISOString(),
          status: 'timeout',
        }),
        draft({
          serverId: serverA.id,
          startedAt: new Date(base + hour).toISOString(),
          status: 'success',
        }),
        draft({
          serverId: serverA.id,
          startedAt: new Date(base + 2 * hour).toISOString(),
          status: 'success',
        }),
      ]);
      const series = store.toolCallSeries({
        from: new Date(base).toISOString(),
        to: new Date(base + 3 * hour).toISOString(),
        bucketSeconds: 3600,
      });
      expect(series).toHaveLength(3);
      expect(series[0]).toEqual({ bucket: Math.floor(base / 1000 / 3600), total: 2, success: 1 });
      expect(series[1]).toEqual({
        bucket: Math.floor((base + hour) / 1000 / 3600),
        total: 1,
        success: 1,
      });
      expect(series[2]).toEqual({
        bucket: Math.floor((base + 2 * hour) / 1000 / 3600),
        total: 1,
        success: 1,
      });
    } finally {
      close();
    }
  });

  it('deletes rows older than the retention boundary in batches', () => {
    const { store, serverA, serverB, close } = createStore();
    try {
      store.insertToolCalls([
        draft({
          serverId: serverA.id,
          startedAt: new Date(Date.now() - 40 * 86_400_000).toISOString(),
        }),
        draft({
          serverId: serverB.id,
          startedAt: new Date(Date.now() - 40 * 86_400_000).toISOString(),
        }),
        draft({ serverId: serverA.id, startedAt: new Date().toISOString() }),
      ]);
      const deleted = store.deleteOldToolCalls(
        new Date(Date.now() - 30 * 86_400_000).toISOString(),
      );
      expect(deleted).toBe(2);
      expect(store.countToolCalls({ limit: 50, offset: 0 })).toBe(1);
    } finally {
      close();
    }
  });

  it('registers the row-cap trigger as a backstop', () => {
    const { databasePath, close } = createStore();
    try {
      const read = new DatabaseSync(databasePath, { readOnly: true });
      const rows = read
        .prepare("SELECT name FROM sqlite_master WHERE type='trigger' AND name='trim_tool_calls'")
        .all();
      expect(rows).toHaveLength(1);
      read.close();
    } finally {
      close();
    }
  });
});

describe('capability snapshot cache', () => {
  const tool = (name: string) => ({
    name,
    description: `tool ${name}`,
    inputSchema: { type: 'object' as const, properties: { id: { type: 'string' as const } } },
  });

  function snapshot(serverId: string, version: number) {
    return {
      serverId,
      version,
      protocolVersion: '2026-07-28',
      protocolEra: 'modern' as const,
      serverInfo: { name: 'fixture', version: '1' },
      capabilities: { tools: {} },
      instructions: null,
      tools: [tool('alpha'), tool('beta')],
      resources: [],
      resourceTemplates: [],
      prompts: [],
      listResults: {
        tools: { tools: [tool('alpha'), tool('beta')] },
        resources: { resources: [] },
        resourceTemplates: { resourceTemplates: [] },
        prompts: { prompts: [] },
      },
      fingerprint: `fp-${version}`,
      refreshedAt: new Date().toISOString(),
    };
  }

  it('decodes once and serves the same object until the row changes', () => {
    const { store, serverA, close } = createStore();
    try {
      store.saveSnapshot(snapshot(serverA.id, 1));
      const first = store.getSnapshot(serverA.id);
      const second = store.getSnapshot(serverA.id);
      expect(first).not.toBeNull();
      // Identity, not just equality: a second decode would produce a new object.
      expect(second).toBe(first);
      expect(first?.tools.map((item) => item.name)).toEqual(['alpha', 'beta']);
    } finally {
      close();
    }
  });

  it('serves a rewritten snapshot immediately after save', () => {
    const { store, serverA, close } = createStore();
    try {
      store.saveSnapshot(snapshot(serverA.id, 1));
      expect(store.getSnapshot(serverA.id)?.version).toBe(1);
      store.saveSnapshot(snapshot(serverA.id, 2));
      expect(store.getSnapshot(serverA.id)?.version).toBe(2);
    } finally {
      close();
    }
  });

  it('drops the cached snapshot when the snapshot row is deleted', () => {
    const { store, serverA, close } = createStore();
    try {
      store.saveSnapshot(snapshot(serverA.id, 1));
      expect(store.getSnapshot(serverA.id)).not.toBeNull();
      store.deleteSnapshot(serverA.id);
      expect(store.getSnapshot(serverA.id)).toBeNull();
    } finally {
      close();
    }
  });

  it('drops the cached snapshot when its server is deleted', () => {
    const { store, serverA, close } = createStore();
    try {
      store.saveSnapshot(snapshot(serverA.id, 1));
      expect(store.getSnapshot(serverA.id)).not.toBeNull();
      store.deleteServer(serverA.id);
      expect(store.getSnapshot(serverA.id)).toBeNull();
    } finally {
      close();
    }
  });

  it('hands out a frozen snapshot so a caller cannot corrupt later requests', () => {
    const { store, serverA, close } = createStore();
    try {
      store.saveSnapshot(snapshot(serverA.id, 1));
      const cached = store.getSnapshot(serverA.id);
      expect(cached).not.toBeNull();
      expect(() => {
        (cached!.tools as unknown as unknown[]).push(tool('injected'));
      }).toThrow();
      expect(store.getSnapshot(serverA.id)?.tools).toHaveLength(2);
    } finally {
      close();
    }
  });
});
