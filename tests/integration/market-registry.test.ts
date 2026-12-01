import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import { RegistryClient } from '../../src/market/registry.js';
import {
  controlRequest,
  createTestRuntime,
  jsonResponse,
} from '../support/runtime.js';

const fixture = readFileSync(new URL('../fixtures/registry-servers.json', import.meta.url), 'utf8');
// Recorded live from GET /v0/servers/com.notion%2Fmcp/versions.
const versionsFixture = readFileSync(
  new URL('../fixtures/registry-versions.json', import.meta.url),
  'utf8',
);

function fixtureRegistry(): RegistryClient {
  return new RegistryClient({
    baseUrl: 'https://registry.test/v0',
    fetch: (async (input: RequestInfo | URL) => {
      const url = new URL(String(input));
      // Mirror production: the bare single-record route is 404, only /versions exists.
      if (url.pathname.endsWith('/versions')) {
        return new Response(versionsFixture, { status: 200 });
      }
      if (url.pathname.startsWith('/v0/servers/')) {
        return new Response(JSON.stringify({ error: 'not found' }), { status: 404 });
      }
      return new Response(fixture, { status: 200 });
    }) as typeof fetch,
  });
}

interface RegistrySearchBody {
  registryUrl: string;
  count: number;
  entries: Array<{
    name: string;
    description: string;
    version: string | null;
    uncertainties: string[];
    remotes: Array<{ type: string; url: string | null }>;
  }>;
}

describe('market registry surface', () => {
  it('serves verbatim registry previews without writing anything', async () => {
    const runtime = createTestRuntime({ registry: fixtureRegistry() });
    try {
      const before = {
        servers: runtime.runtime.store.listServers().length,
        credentials: runtime.runtime.store.listCredentials().length,
        installations: runtime.runtime.store.listInstallations().length,
      };
      const response = await controlRequest(
        runtime.runtime,
        runtime.controlKey,
        'GET',
        '/api/v1/market/registry?query=github&limit=3',
      );
      expect(response.status).toBe(200);
      const body = (await jsonResponse(response)) as RegistrySearchBody;
      expect(body.registryUrl).toBe('https://registry.test/v0/servers?search=github&limit=3');
      expect(body.count).toBe(6);
      const preserved = body.entries.find((entry) => entry.name.startsWith('ai.agentapigate/'));
      expect(preserved?.description).toBe(
        'GitHub trending repos,  HuggingFace trending AI models & arXiv academic paper search remote MCP API.',
      );
      expect(preserved?.version).toBe('1.3.0');
      expect(preserved?.remotes).toEqual([
        { type: 'streamable-http', url: 'https://mcp.agentapigate.ai/mcp', details: {} },
      ]);
      expect(preserved?.uncertainties).toEqual([]);
      expect(body.entries.find((entry) => entry.name === 'io.example/no-version')?.uncertainties)
        .toContain('The registry record does not state a version.');

      const after = {
        servers: runtime.runtime.store.listServers().length,
        credentials: runtime.runtime.store.listCredentials().length,
        installations: runtime.runtime.store.listInstallations().length,
      };
      expect(after).toEqual(before);
    } finally {
      await runtime.close();
    }
  });

  it('fetches a single record by its exact name', async () => {
    const runtime = createTestRuntime({ registry: fixtureRegistry() });
    try {
      const response = await controlRequest(
        runtime.runtime,
        runtime.controlKey,
        'GET',
        `/api/v1/market/registry/preview?name=${encodeURIComponent('com.notion/mcp')}`,
      );
      expect(response.status).toBe(200);
      const body = (await jsonResponse(response)) as {
        name: string;
        version: string | null;
        uncertainties: string[];
      };
      expect(body.name).toBe('com.notion/mcp');
      expect(body.version).toBe('1.2.0');
      expect(body.uncertainties).toContain(
        'The registry record lists 2 remote endpoints; choose one deliberately.',
      );
    } finally {
      await runtime.close();
    }
  });

  it('reports an unreachable registry as a gateway error, not an empty result', async () => {
    const runtime = createTestRuntime({
      registry: new RegistryClient({
        baseUrl: 'https://registry.test/v0',
        fetch: (async () => {
          throw new Error('getaddrinfo ENOTFOUND registry.test');
        }) as typeof fetch,
      }),
    });
    try {
      const response = await controlRequest(
        runtime.runtime,
        runtime.controlKey,
        'GET',
        '/api/v1/market/registry?query=x',
      );
      expect(response.status).toBe(502);
      const body = (await response.json()) as { error?: { code?: string } };
      expect(body.error?.code).toBe('registry_unreachable');
    } finally {
      await runtime.close();
    }
  });
});