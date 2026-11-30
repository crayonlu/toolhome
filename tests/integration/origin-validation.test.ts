import { z } from 'zod';
import { describe, expect, it } from 'vitest';
import { startRemoteFixture } from '../support/remote-fixture.js';
import {
  applicationFetch,
  controlRequest,
  createTestRuntime,
  jsonResponse,
} from '../support/runtime.js';

const issuedKeySchema = z.object({
  key: z.object({ id: z.string() }),
  secret: z.string().min(1),
});

/**
 * The 2026-07-28 revision makes Origin validation a MUST on every request: a
 * request carrying a foreign `Origin` must be answered 403, and a missing one
 * (non-browser clients) passes. These drive the shipped data-plane and
 * management handlers with the real request paths.
 */
const modernMeta = {
  'io.modelcontextprotocol/protocolVersion': '2026-07-28',
  'io.modelcontextprotocol/clientInfo': { name: 'probe', version: '1' },
  'io.modelcontextprotocol/clientCapabilities': {},
};

function modernToolsList(): { body: string; headers: Record<string, string> } {
  return {
    body: JSON.stringify({
      jsonrpc: '2.0',
      id: 1,
      method: 'tools/list',
      params: { _meta: modernMeta },
    }),
    headers: {
      'content-type': 'application/json',
      accept: 'application/json, text/event-stream',
      'MCP-Protocol-Version': '2026-07-28',
      'Mcp-Method': 'tools/list',
    },
  };
}

describe('Origin and Host validation (2026-07-28)', () => {
  it('answers a request without an Origin, rejects a foreign one, and allows its own', async () => {
    const testRuntime = createTestRuntime();
    try {
      const issued = issuedKeySchema.parse(
        await jsonResponse(
          await controlRequest(
            testRuntime.runtime,
            testRuntime.controlKey,
            'POST',
            '/api/v1/access-keys',
            { name: 'origin-probe' },
          ),
        ),
      );
      const origin = testRuntime.runtime.config.publicUrl.origin;
      const { body, headers } = modernToolsList();

      // A non-browser client sends no Origin: the check must not get in the way.
      const anonymous = await applicationFetch(
        testRuntime.runtime,
        new URL('/mcp', testRuntime.runtime.config.publicUrl).href,
        {
          method: 'POST',
          headers: { ...headers, authorization: `Bearer ${issued.secret}` },
          body,
        },
      );
      expect(anonymous.status).toBe(200);
      expect(await anonymous.json()).toMatchObject({ result: { resultType: 'complete' } });

      // A browser from the instance's own origin is allowed.
      const sameOrigin = await applicationFetch(
        testRuntime.runtime,
        new URL('/mcp', testRuntime.runtime.config.publicUrl).href,
        {
          method: 'POST',
          headers: { ...headers, authorization: `Bearer ${issued.secret}`, origin },
          body,
        },
      );
      expect(sameOrigin.status).toBe(200);

      // A page on another origin is DNS-rebinding traffic: 403, before auth.
      const foreign = await applicationFetch(
        testRuntime.runtime,
        new URL('/mcp', testRuntime.runtime.config.publicUrl).href,
        {
          method: 'POST',
          headers: {
            ...headers,
            authorization: `Bearer ${issued.secret}`,
            origin: 'https://evil.example.com',
          },
          body,
        },
      );
      expect(foreign.status).toBe(403);
      const rejected = await foreign.json();
      expect(JSON.stringify(rejected)).toContain('Invalid Origin');

      // A foreign Host is rejected too.
      const request = new Request('http://toolhome.test/mcp', {
        method: 'POST',
        headers: { ...headers, authorization: `Bearer ${issued.secret}` },
        body,
      });
      request.headers.set('host', 'evil.example.com');
      const badHost = await testRuntime.runtime.app.fetch(request);
      expect(badHost.status).toBe(403);

      // The management plane carries the same requirement.
      const management = await applicationFetch(
        testRuntime.runtime,
        new URL('/manage/mcp', testRuntime.runtime.config.publicUrl).href,
        {
          method: 'POST',
          headers: {
            ...headers,
            authorization: `Bearer ${testRuntime.controlKey}`,
            origin: 'https://evil.example.com',
          },
          body,
        },
      );
      expect(management.status).toBe(403);
    } finally {
      await testRuntime.close();
    }
  });

  it('still serves the aggregate when the Host is the instance host', async () => {
    const testRuntime = createTestRuntime();
    try {
      const issued = issuedKeySchema.parse(
        await jsonResponse(
          await controlRequest(
            testRuntime.runtime,
            testRuntime.controlKey,
            'POST',
            '/api/v1/access-keys',
            { name: 'origin-probe-2' },
          ),
        ),
      );
      const { body, headers } = modernToolsList();
      // Register one reachable upstream so the aggregate has tools to expose.
      const remote = await startRemoteFixture();
      try {
        const credential = z.object({ id: z.string() }).parse(
          await jsonResponse(
            await controlRequest(
              testRuntime.runtime,
              testRuntime.controlKey,
              'POST',
              '/api/v1/credentials',
              {
                name: 'Remote bearer',
                payload: { type: 'bearer', token: 'remote-fixture-token' },
              },
            ),
          ),
        );
        await jsonResponse(
          await controlRequest(
            testRuntime.runtime,
            testRuntime.controlKey,
            'POST',
            '/api/v1/servers',
            {
              slug: 'remote-one',
              name: 'Remote one',
              kind: 'remote',
              transport: {
                type: 'streamable-http',
                url: remote.url.toString(),
                protocolMode: 'modern',
                allowSseFallback: false,
                headers: {},
              },
              credentialId: credential.id,
              enabled: true,
              settings: { maxConcurrency: 4 },
            },
          ),
        );

        const response = await applicationFetch(
          testRuntime.runtime,
          new URL('/mcp', testRuntime.runtime.config.publicUrl).href,
          {
            method: 'POST',
            headers: { ...headers, authorization: `Bearer ${issued.secret}` },
            body,
          },
        );
        expect(response.status).toBe(200);
        const result = await response.json();
        expect(result.result.resultType).toBe('complete');
        expect(result.result._meta['io.modelcontextprotocol/serverInfo']).toMatchObject({
          name: 'toolhome',
        });
      } finally {
        await remote.close();
      }
    } finally {
      await testRuntime.close();
    }
  });
});
