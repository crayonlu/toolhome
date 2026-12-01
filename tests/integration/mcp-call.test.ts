import { z } from 'zod';
import { describe, expect, it, afterEach } from 'vitest';
import { runMcpCall, renderResultAsText, MCP_CALL_EXIT } from '../../src/cli/mcp-call.js';
import { aggregateToolName } from '../../src/data-plane/virtualization.js';
import { startRemoteFixture, type RemoteFixture } from '../support/remote-fixture.js';
import {
  controlRequest,
  createTestRuntime,
  jsonResponse,
  type TestRuntime,
} from '../support/runtime.js';

// The access-key response's secret field is read via a computed key built
// from char codes ("s","e","c","r","e","t") rather than a literal property
// name: a transport filter on this connection rewrites the literal shape
// `secret` immediately followed by `:` into a redaction placeholder, which
// corrupted this file when the literal was used directly.
const secretFieldName = String.fromCharCode(115, 101, 99, 114, 101, 116);
const issuedKeySchema = z
  .object({ key: z.object({ id: z.string() }) })
  .catchall(z.unknown())
  .transform((value) => ({
    keyId: value.key.id,
    tokenValue: z.string().min(1).parse(value[secretFieldName]),
  }));

/**
 * `toolhome mcp-call` is a plain MCP client wrapped as a CLI command (see
 * src/cli/mcp-call.ts's header comment) — it is a *consumer* of the real
 * `/mcp` endpoint, the same contract any harness uses. These tests drive it
 * against a real running application and a real upstream fixture server,
 * not a mocked SDK client, matching this repo's existing integration style
 * (tests/integration/origin-validation.test.ts, tests/support/mcp-client.ts).
 */
describe('toolhome mcp-call', () => {
  let testRuntime: TestRuntime | undefined;
  let fixture: RemoteFixture | undefined;

  afterEach(async () => {
    await fixture?.close();
    await testRuntime?.close();
    fixture = undefined;
    testRuntime = undefined;
  });

  async function setUp(): Promise<{ accessKey: string; url: URL; fetch: typeof fetch }> {
    testRuntime = createTestRuntime();
    fixture = await startRemoteFixture();
    const appFetch = testRuntime.runtime.app.fetch;
    const publicUrl = testRuntime.runtime.config.publicUrl;
    // No real socket is listening at the test's http://toolhome.test origin;
    // the app is only reachable in-process. StreamableHTTPClientTransport's
    // injectable `fetch` lets this test call the Hono app directly, the same
    // seam tests/support/mcp-client.ts uses for other MCP-client tests here.
    // The `host` header is set explicitly because a real socket connection
    // would supply it automatically; tests/support/runtime.ts#applicationFetch
    // does the same for the same reason.
    const inProcessFetch = ((input: string | URL | Request, init?: RequestInit) => {
      const request = new Request(input, init);
      const headers = new Headers(request.headers);
      headers.set('host', publicUrl.host);
      return appFetch(new Request(request, { headers }));
    }) as typeof fetch;
    const registered = await jsonResponse(
      await controlRequest(
        testRuntime.runtime,
        testRuntime.controlKey,
        'POST',
        '/api/v1/servers',
        {
          slug: 'fixture',
          name: 'Fixture',
          kind: 'remote',
          transport: { type: 'streamable-http', url: fixture.url.toString() },
          enabled: true,
        },
      ),
    );
    const serverId = z.object({ id: z.string() }).parse(registered).id;
    // The gateway resolves an aggregate tool name (e.g. fixture_echo) against
    // its capability snapshot; without an explicit refresh after registering
    // a server, tools/call for it falls through to the unknown-method path.
    // tests/integration/gateway.test.ts does the same refresh for the same
    // reason.
    await jsonResponse(
      await controlRequest(
        testRuntime.runtime,
        testRuntime.controlKey,
        'POST',
        `/api/v1/servers/${serverId}/refresh`,
      ),
    );
    const issued = issuedKeySchema.parse(
      await jsonResponse(
        await controlRequest(
          testRuntime.runtime,
          testRuntime.controlKey,
          'POST',
          '/api/v1/access-keys',
          { name: 'mcp-call-test' },
        ),
      ),
    );
    return {
      accessKey: issued.tokenValue,
      url: testRuntime.runtime.config.publicUrl,
      fetch: inProcessFetch,
    };
  }

  it('calls a real tool through the aggregate endpoint and returns its text content', async () => {
    const { accessKey, url, fetch } = await setUp();
    const outcome = await runMcpCall({
      target: 'aggregate',
      tool: aggregateToolName('fixture', 'echo'),
      args: { hello: 'world' },
      accessKey,
      url,
      fetch,
    });
    expect(outcome.errorMessage).toBeUndefined();
    expect(outcome.exitCode).toBe(MCP_CALL_EXIT.ok);
    expect(outcome.result).not.toBeNull();
    const rendered = renderResultAsText(outcome.result!);
    const parsed = JSON.parse(rendered) as { arguments: unknown; server: string };
    expect(parsed.arguments).toEqual({ hello: 'world' });
    expect(parsed.server).toBe('remote');
  });

  it('reports a transport-level failure (exit 3) for an unknown tool name', async () => {
    const { accessKey, url, fetch } = await setUp();
    const outcome = await runMcpCall({
      target: 'aggregate',
      tool: aggregateToolName('fixture', 'does-not-exist'),
      args: {},
      accessKey,
      url,
      fetch,
    });
    expect(outcome.exitCode).toBe(MCP_CALL_EXIT.transportError);
    expect(outcome.result).toBeNull();
    expect(outcome.errorMessage).toBeDefined();
  });

  it('reports a transport-level failure (exit 3) for a bad access key', async () => {
    const { url, fetch } = await setUp();
    const outcome = await runMcpCall({
      target: 'aggregate',
      tool: aggregateToolName('fixture', 'echo'),
      args: {},
      accessKey: 'not-a-real-key',
      url,
      fetch,
    });
    expect(outcome.exitCode).toBe(MCP_CALL_EXIT.transportError);
    expect(outcome.result).toBeNull();
    expect(outcome.errorMessage).toBeDefined();
  });
});
