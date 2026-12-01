import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import { RegistryClient, normalizeRegistryRecord } from '../../src/market/registry.js';

const fixture = JSON.parse(
  readFileSync(new URL('../fixtures/registry-servers.json', import.meta.url), 'utf8'),
) as { servers: unknown[] };
// Recorded live from GET /v0/servers/com.notion%2Fmcp/versions (three versions).
const versionsFixture = JSON.parse(
  readFileSync(new URL('../fixtures/registry-versions.json', import.meta.url), 'utf8'),
) as { servers: Array<{ server: { version: string }; _meta?: Record<string, unknown> }> };

function entry(name: string) {
  const found = fixture.servers
    .map((record) => normalizeRegistryRecord(record, 'https://registry.test/v0'))
    .find((item) => item.name === name);
  if (found === undefined) throw new Error(`fixture entry missing: ${name}`);
  return found;
}

describe('official MCP Registry normalization', () => {
  it('preserves the registry wording byte for byte', () => {
    const result = entry('ai.agentapigate/github-huggingface-arxiv-papers-repos-search-api-mcp');
    expect(result.description).toBe(
      'GitHub trending repos,  HuggingFace trending AI models & arXiv academic paper search remote MCP API.',
    );
    expect(result.version).toBe('1.3.0');
    expect(result.websiteUrl).toBe('https://agentapigate.ai');
    expect(result.repositoryUrl).toBe('https://github.com/agentapigate/mcp');
    expect(result.remotes).toEqual([
      {
        type: 'streamable-http',
        url: 'https://mcp.agentapigate.ai/mcp',
        details: {},
      },
    ]);
    expect(result.uncertainties).toEqual([]);
  });

  it('reports an absent version instead of guessing one', () => {
    const result = entry('io.example/no-version');
    expect(result.version).toBeNull();
    expect(result.uncertainties).toContain('The registry record does not state a version.');
  });

  it('reports a record that lists both a package and a remote endpoint', () => {
    const result = entry('io.example/both-package-and-remote');
    expect(result.packages).toHaveLength(1);
    expect(result.remotes).toHaveLength(1);
    expect(result.packages[0]).toMatchObject({
      registryType: 'npm',
      identifier: '@example/mcp-server',
      version: '2.0.0',
      runtimeHint: null,
    });
    expect(result.uncertainties).toContain(
      'The registry record lists both packages and remote endpoints; choose one deliberately.',
    );
  });

  it('counts multiple remote endpoints instead of picking one', () => {
    const result = entry('io.example/multiple-remotes');
    expect(result.remotes.map((remote) => remote.url)).toEqual([
      'https://one.example.test/mcp',
      'https://two.example.test/sse',
    ]);
    expect(result.uncertainties).toContain(
      'The registry record lists 2 remote endpoints; choose one deliberately.',
    );
  });

  it('reports a record with no endpoints at all', () => {
    const result = entry('io.example/no-endpoint');
    expect(result.packages).toEqual([]);
    expect(result.remotes).toEqual([]);
    expect(result.uncertainties).toContain(
      'The registry record lists neither a package nor a remote endpoint, so ToolHome cannot say how to run it.',
    );
  });

  it('keeps package-only records verbatim', () => {
    const result = entry('io.example/package-only');
    expect(result.version).toBe('3.4.5');
    expect(result.packages[0]).toMatchObject({
      registryType: 'npm',
      identifier: '@example/package-only',
      version: '3.4.5',
      runtimeHint: 'npx',
      transport: { type: 'stdio', url: null },
    });
  });

  it('searches through the injected transport and never writes', async () => {
    const calls: Array<{ url: string; method: string }> = [];
    const client = new RegistryClient({
      baseUrl: 'https://registry.test/v0/',
      fetch: (async (input: RequestInfo | URL, init?: RequestInit) => {
        calls.push({ url: String(input), method: init?.method ?? 'GET' });
        return new Response(JSON.stringify(fixture), { status: 200 });
      }) as typeof fetch,
    });
    const result = await client.search('github', 2);
    expect(result.entries).toHaveLength(6);
    expect(result.registryUrl).toBe('https://registry.test/v0/servers?search=github&limit=2');
    expect(calls).toEqual([
      { url: 'https://registry.test/v0/servers?search=github&limit=2', method: 'GET' },
    ]);
  });

  it('surfaces an unreachable registry as a clear error', async () => {
    const client = new RegistryClient({
      baseUrl: 'https://registry.test/v0',
      fetch: (async () => {
        throw new Error('getaddrinfo ENOTFOUND registry.test');
      }) as typeof fetch,
    });
    await expect(client.search('x')).rejects.toThrow(/unreachable/);
  });
});
describe('official MCP Registry single-record preview', () => {
  function versionedClient(payload: unknown, calls: string[]): RegistryClient {
    return new RegistryClient({
      baseUrl: 'https://registry.test/v0',
      fetch: (async (input: RequestInfo | URL) => {
        const url = String(input);
        calls.push(url);
        // The registry answers the bare route with 404; only /versions exists.
        if (new URL(url).pathname.endsWith('/versions')) {
          return new Response(JSON.stringify(payload), { status: 200 });
        }
        return new Response(JSON.stringify({ error: 'not found' }), { status: 404 });
      }) as typeof fetch,
    });
  }

  it('reads /versions and selects the version the registry marks latest', async () => {
    const calls: string[] = [];
    const client = versionedClient(versionsFixture, calls);
    const entry = await client.get('com.notion/mcp');
    expect(entry.name).toBe('com.notion/mcp');
    expect(entry.version).toBe('1.2.0');
    expect(entry.registryUrl).toBe(
      'https://registry.test/v0/servers/com.notion%2Fmcp/versions',
    );
    expect(calls).toEqual(['https://registry.test/v0/servers/com.notion%2Fmcp/versions']);
    // Notion publishes two remote endpoints: the preview says so instead of picking one.
    expect(entry.uncertainties).toContain(
      'The registry record lists 2 remote endpoints; choose one deliberately.',
    );
  });

  it('falls back to the highest version when the registry marks none latest', async () => {
    const stripped = {
      servers: versionsFixture.servers
        .map((record) => ({ server: record.server }))
        .reverse(),
    };
    const calls: string[] = [];
    const entry = await versionedClient(stripped, calls).get('com.notion/mcp');
    expect(entry.version).toBe('1.2.0');
  });

  it('reports a name the registry has no versions for', async () => {
    const client = versionedClient({ servers: [], metadata: { count: 0 } }, []);
    await expect(client.get('io.example/missing')).rejects.toThrow(/no versions/);
  });
});
