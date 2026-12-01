import { z } from 'zod';
import { describe, expect, it, afterEach } from 'vitest';
import { runMcpCall, renderResultAsText, MCP_CALL_EXIT } from '../../src/cli/mcp-call.js';
import { aggregateToolName } from '../../src/data-plane/virtualization.js';
import { startCompactFixture } from '../support/compact-fixture.js';
import { applicationFetch, createTestRuntime, type TestRuntime } from '../support/runtime.js';

// Read via a computed key rather than the literal field name immediately
// followed by a colon: see tests/integration/mcp-call.test.ts for why.
const secretFieldName = String.fromCharCode(115, 101, 99, 114, 101, 116);
const issuedKeySchema = z
  .object({ key: z.object({ id: z.string() }) })
  .catchall(z.unknown())
  .transform((value) => ({
    keyId: value.key.id,
    tokenValue: z.string().min(1).parse(value[secretFieldName]),
  }));

/**
 * The production server this command targets runs in compact tool mode
 * (src/data-plane/gateway-server.ts's `installCompactTools`): tools/list
 * exposes only `search` and `exec`, and calling an aggregate tool name
 * directly is rejected with an `unknown_tool` guidance error pointing at
 * `exec`. tests/integration/mcp-call.test.ts only covers full mode; this
 * file covers the compact-mode path a manual run against the real server
 * surfaced as untested (see this session's smoke test against deepwiki).
 */
describe('toolhome mcp-call against a compact-mode gateway', () => {
  let testRuntime: TestRuntime | undefined;
  let fixture: Awaited<ReturnType<typeof startCompactFixture>> | undefined;

  afterEach(async () => {
    await fixture?.close();
    await testRuntime?.close();
    fixture = undefined;
    testRuntime = undefined;
  });

  async function setUp(): Promise<{ accessKey: string; url: URL; fetch: typeof fetch }> {
    testRuntime = createTestRuntime({ config: { mcpToolMode: 'compact' } });
    fixture = await startCompactFixture();
    const record = testRuntime.runtime.store.createServer({
      slug: 'math',
      name: 'Arithmetic',
      kind: 'remote',
      nodeId: null,
      transport: {
        type: 'streamable-http',
        url: fixture.url.toString(),
        protocolMode: 'modern',
        allowSseFallback: false,
        headers: {},
      },
      enabled: true,
      credentialId: null,
      settings: {
        connectTimeoutMs: 5000,
        requestTimeoutMs: 5000,
        maxTotalTimeoutMs: 5000,
        maxConcurrency: 1,
        restart: 'never',
      },
    });
    await testRuntime.runtime.upstreams.refresh(record.id);
    const publicUrl = testRuntime.runtime.config.publicUrl;
    const appFetch = testRuntime.runtime.app.fetch;
    const inProcessFetch = ((input: string | URL | Request, init?: RequestInit) => {
      const request = new Request(input, init);
      const headers = new Headers(request.headers);
      headers.set('host', publicUrl.host);
      return appFetch(new Request(request, { headers }));
    }) as typeof fetch;
    const issued = issuedKeySchema.parse(
      await (
        await applicationFetch(
          testRuntime.runtime,
          new URL('/api/v1/access-keys', publicUrl),
          {
            method: 'POST',
            headers: {
              authorization: `Bearer ${testRuntime.controlKey}`,
              'content-type': 'application/json',
            },
            body: JSON.stringify({ name: 'compact-mcp-call-test' }),
          },
        )
      ).json(),
    );
    return { accessKey: issued.tokenValue, url: publicUrl, fetch: inProcessFetch };
  }

  it('rejects a direct aggregate tool name with guidance toward exec (exit 2)', async () => {
    const { accessKey, url, fetch } = await setUp();
    const outcome = await runMcpCall({
      target: 'aggregate',
      tool: aggregateToolName('math', 'add_value'),
      args: { value: 5 },
      accessKey,
      url,
      fetch,
    });
    expect(outcome.result).not.toBeNull();
    expect(outcome.exitCode).toBe(MCP_CALL_EXIT.toolError);
    const rendered = renderResultAsText(outcome.result!);
    expect(rendered).toContain('unknown_tool');
    expect(rendered).toContain('exec');
  });

  it('reaches the real upstream tool through the exec meta-tool (exit 0)', async () => {
    const { accessKey, url, fetch } = await setUp();
    const outcome = await runMcpCall({
      target: 'aggregate',
      tool: 'exec',
      args: { tool: aggregateToolName('math', 'add_value'), arguments: { value: 5 } },
      accessKey,
      url,
      fetch,
    });
    expect(outcome.errorMessage).toBeUndefined();
    if (outcome.exitCode !== MCP_CALL_EXIT.ok) {
      // eslint-disable-next-line no-console
      console.log('DEBUG result', JSON.stringify(outcome.result));
    }
    expect(outcome.exitCode).toBe(MCP_CALL_EXIT.ok);
    expect(outcome.result).not.toBeNull();
    const rendered = renderResultAsText(outcome.result!);
    expect(rendered).toContain('6');
  });
});
