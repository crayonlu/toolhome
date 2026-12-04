/**
 * Gateway performance harness.
 *
 * Everything here is measured, nothing is estimated. The upstreams are local
 * fixtures that answer instantly, so a number reflects the gateway's own cost
 * (HTTP + JSON-RPC + SQLite + virtualization + serialization) rather than a
 * third party's latency. Requests go through `app.fetch` — the same Hono app
 * `npm start` serves — so the HTTP stack is included but TCP is not, which is
 * what makes runs comparable between machines.
 *
 * Usage:
 *   npm run bench -- --mode full --servers 17 --tools 40
 *   npm run bench -- --mode compact --json bench-results/compact.json
 */
import { serve, type ServerType } from '@hono/node-server';
import { createMcpHandler, Server } from '@modelcontextprotocol/server';
import { mkdirSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { once } from 'node:events';
import { createApplication, type ApplicationRuntime } from '../src/app.js';
import { aggregateToolName } from '../src/data-plane/virtualization.js';
import type { RuntimeConfig } from '../src/config.js';

interface Args {
  mode: 'full' | 'compact';
  servers: number;
  tools: number;
  iterations: number;
  warmup: number;
  concurrency: number;
  maxConcurrency: number;
  upstreamDelay: number;
  json?: string;
  label: string;
}

function parseArgs(argv: string[]): Args {
  const get = (name: string): string | undefined => {
    const index = argv.indexOf(`--${name}`);
    return index === -1 ? undefined : argv[index + 1];
  };
  return {
    mode: get('mode') === 'compact' ? 'compact' : 'full',
    servers: Number(get('servers') ?? 17),
    tools: Number(get('tools') ?? 40),
    iterations: Number(get('iterations') ?? 200),
    warmup: Number(get('warmup') ?? 30),
    concurrency: Number(get('concurrency') ?? 8),
    maxConcurrency: Number(get('max-concurrency') ?? 1),
    upstreamDelay: Number(get('upstream-delay') ?? 0),
    label: get('label') ?? 'run',
    ...(get('json') === undefined ? {} : { json: get('json')! }),
  };
}

// ── Upstream fixtures ──────────────────────────────────────────────────────

/**
 * One HTTP server hosting every upstream at `/u/{index}`. Realistic tool
 * definitions matter: descriptions and nested input schemas are what
 * canonicalization, name encoding and JSON serialization actually chew on, so
 * a 3-field toy tool would understate the cost.
 */
async function startUpstreams(
  toolsPerServer: number,
  delayMs: number,
): Promise<{
  origin: string;
  close(): Promise<void>;
}> {
  const handler = createMcpHandler(
    () => {
      const server = new Server(
        { name: 'bench-upstream', version: '1.0.0' },
        { capabilities: { tools: { listChanged: false } } },
      );
      server.setRequestHandler('tools/list', async () => {
        if (delayMs > 0) await new Promise((done) => setTimeout(done, delayMs));
        return {
          tools: Array.from({ length: toolsPerServer }, (_, index) => ({
            name: `tool_${index}_action`,
            title: `Tool ${index}`,
            description:
              `Performs operation ${index} against the fixture resource. ` +
              'Supports filtering, pagination and projection of the result set.',
            inputSchema: {
              type: 'object' as const,
              properties: {
                id: { type: 'string' as const, description: 'Resource identifier' },
                query: { type: 'string' as const, description: 'Free-text filter' },
                limit: { type: 'integer' as const, minimum: 1, maximum: 100, default: 20 },
                options: {
                  type: 'object' as const,
                  properties: {
                    includeArchived: { type: 'boolean' as const, default: false },
                    sort: { type: 'string' as const, enum: ['asc', 'desc'] },
                  },
                },
              },
              required: ['id'],
            },
          })),
        };
      });
      server.setRequestHandler('tools/call', async (request) => {
        if (delayMs > 0) await new Promise((done) => setTimeout(done, delayMs));
        return {
          content: [{ type: 'text' as const, text: `ok:${request.params.name}` }],
        };
      });
      return server;
    },
    { keepAliveMs: 0 },
  );

  const server: ServerType = serve({
    hostname: '127.0.0.1',
    port: 0,
    fetch(request) {
      const path = new URL(request.url).pathname;
      if (!/^\/u\/\d+$/.test(path)) return new Response('not found', { status: 404 });
      return handler.fetch(request);
    },
  });
  await once(server, 'listening');
  const address = server.address();
  if (!address || typeof address === 'string') throw new Error('upstream address unavailable');
  return {
    origin: `http://127.0.0.1:${address.port}`,
    async close() {
      await handler.close();
      await new Promise<void>((done, fail) =>
        server.close((error) => (error ? fail(error) : done())),
      );
    },
  };
}

// ── Measurement ────────────────────────────────────────────────────────────

interface Sample {
  name: string;
  bytes: number;
  samples: number[];
  extra?: Record<string, number | string>;
}

function percentile(sorted: number[], p: number): number {
  if (sorted.length === 0) return 0;
  const rank = Math.ceil((p / 100) * sorted.length) - 1;
  return sorted[Math.min(sorted.length - 1, Math.max(0, rank))]!;
}

function summarize(
  name: string,
  bytes: number,
  samples: number[],
  extra?: Sample['extra'],
): Sample {
  return { name, bytes, samples, ...(extra === undefined ? {} : { extra }) };
}

/**
 * Runs one scenario. `BENCH_ONLY` narrows a run to scenarios whose name
 * contains the given text, which is how a CPU profile is attributed to one
 * path instead of the whole mixed workload.
 */
async function measure(
  name: string,
  run: () => Promise<number>,
  options: { warmup: number; iterations: number },
): Promise<Sample> {
  const only = process.env.BENCH_ONLY;
  if (only !== undefined && !name.includes(only)) return summarize(name, 0, []);
  for (let index = 0; index < options.warmup; index += 1) await run();
  const samples: number[] = [];
  let bytes = 0;
  for (let index = 0; index < options.iterations; index += 1) {
    const started = performance.now();
    bytes = await run();
    samples.push(performance.now() - started);
  }
  return summarize(name, bytes, samples);
}

const modernMeta = {
  'io.modelcontextprotocol/protocolVersion': '2026-07-28',
  'io.modelcontextprotocol/clientInfo': { name: 'bench', version: '1' },
  'io.modelcontextprotocol/clientCapabilities': {},
};

function rpc(method: string, params: Record<string, unknown> = {}): string {
  return JSON.stringify({
    jsonrpc: '2.0',
    id: 1,
    method,
    params: { ...params, _meta: modernMeta },
  });
}

/** 2026-07-28 requires Mcp-Name to agree with the body for tool calls. */
function callHeaders(name: string): Record<string, string> {
  return { 'Mcp-Method': 'tools/call', 'Mcp-Name': name };
}

async function post(
  runtime: ApplicationRuntime,
  path: string,
  body: string,
  headers: Record<string, string>,
): Promise<Response> {
  return runtime.app.fetch(
    new Request(new URL(path, runtime.config.publicUrl), {
      method: 'POST',
      headers: {
        host: runtime.config.publicUrl.host,
        'content-type': 'application/json',
        accept: 'application/json, text/event-stream',
        'MCP-Protocol-Version': '2026-07-28',
        ...headers,
      },
      body,
    }),
  );
}

async function control(
  runtime: ApplicationRuntime,
  key: string,
  method: string,
  path: string,
  body?: unknown,
): Promise<Response> {
  return runtime.app.fetch(
    new Request(new URL(path, runtime.config.publicUrl), {
      method,
      headers: {
        host: runtime.config.publicUrl.host,
        authorization: `Bearer ${key}`,
        ...(body === undefined ? {} : { 'content-type': 'application/json' }),
      },
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
    }),
  );
}

// ── Main ───────────────────────────────────────────────────────────────────

async function main(): Promise<void> {
  const args = parseArgs(process.argv.slice(2));
  const upstreams = await startUpstreams(args.tools, args.upstreamDelay);
  const controlKey = 'tch_ctl_bench-bootstrap-control-key-000000000000000000001';
  const dataDir = join(tmpdir(), 'toolhome-bench', `${args.label}-${Date.now()}`);
  mkdirSync(dataDir, { recursive: true, mode: 0o700 });

  const config: RuntimeConfig = {
    host: '127.0.0.1',
    port: 3344,
    publicUrl: new URL('http://toolhome.test'),
    dataDir,
    databasePath: resolve(dataDir, 'toolhome.sqlite'),
    masterKey: 'bench-master-encryption-key-000000000000000000000001',
    bootstrapControlKey: controlKey,
    allowedHosts: ['toolhome.test'],
    logLevel: 'error',
    oauthUrlClientId: true,
    marketDir: resolve(dataDir, 'market'),
    callsRetentionDays: 30,
    oauthRefreshIntervalSeconds: 3600,
    mcpToolMode: args.mode,
  };

  const bootStart = performance.now();
  const runtime = createApplication(config);
  const bootMs = performance.now() - bootStart;

  const results: Sample[] = [];
  let seedMs = 0;
  try {
    // Seed M upstream servers and let each build its capability snapshot.
    const seedStart = performance.now();
    const ids: string[] = [];
    for (let index = 0; index < args.servers; index += 1) {
      const created = await control(runtime, controlKey, 'POST', '/api/v1/servers', {
        slug: `bench-${index}`,
        name: `Bench ${index}`,
        kind: 'remote',
        transport: {
          type: 'streamable-http',
          url: `${upstreams.origin}/u/${index}`,
          protocolMode: 'modern',
        },
        // Set at creation, not by a later PATCH: a settings update bumps the
        // server record and invalidates compact observations mid-run.
        settings: { maxConcurrency: args.maxConcurrency },
      });
      if (!created.ok) throw new Error(`create failed: ${await created.text()}`);
      ids.push(((await created.json()) as { id: string }).id);
    }
    await Promise.all(
      ids.map((id) => control(runtime, controlKey, 'POST', `/api/v1/servers/${id}/refresh`)),
    );
    seedMs = performance.now() - seedStart;

    const keyResponse = await control(runtime, controlKey, 'POST', '/api/v1/access-keys', {
      name: 'bench',
    });
    const { secret } = (await keyResponse.json()) as { secret: string };
    const auth = { authorization: `Bearer ${secret}` };
    const timing = { warmup: args.warmup, iterations: args.iterations };
    /** The aggregate name for the fixture tool, computed by the shipped encoder. */
    const targetTool = aggregateToolName('bench-0', 'tool_0_action');

    const consume = async (response: Response): Promise<number> => {
      const text = await response.text();
      if (response.status !== 200)
        throw new Error(`HTTP ${response.status}: ${text.slice(0, 200)}`);
      return Buffer.byteLength(text);
    };

    // A real invocation per exposure mode. In compact mode the aggregate only
    // exposes `search`/`exec`, so calling a tool by its own name would measure
    // an error path instead of a proxy hop.
    const gatewayCall = (): { body: string; headers: Record<string, string> } =>
      args.mode === 'compact'
        ? {
            body: rpc('tools/call', {
              name: 'exec',
              arguments: { tool: targetTool, arguments: { id: 'x' } },
            }),
            headers: callHeaders('exec'),
          }
        : {
            body: rpc('tools/call', { name: targetTool, arguments: { id: 'x' } }),
            headers: callHeaders(targetTool),
          };

    // Direct-to-upstream baselines. The fixtures share this process's event
    // loop, so their own cost lands inside the gateway numbers; subtracting
    // these rows is what turns a wall-clock reading into "what the proxy adds".
    const directList = async (): Promise<number> => {
      const responses = await Promise.all(
        Array.from({ length: args.servers }, (_, index) =>
          fetch(`${upstreams.origin}/u/${index}`, {
            method: 'POST',
            headers: {
              'content-type': 'application/json',
              accept: 'application/json, text/event-stream',
              'MCP-Protocol-Version': '2026-07-28',
              'Mcp-Method': 'tools/list',
            },
            body: rpc('tools/list'),
          }),
        ),
      );
      return (await Promise.all(responses.map(consume))).reduce((sum, value) => sum + value, 0);
    };
    const directCall = async (): Promise<number> => {
      const response = await fetch(`${upstreams.origin}/u/0`, {
        method: 'POST',
        headers: {
          'content-type': 'application/json',
          accept: 'application/json, text/event-stream',
          'MCP-Protocol-Version': '2026-07-28',
          ...callHeaders('tool_0_action'),
        },
        body: rpc('tools/call', { name: 'tool_0_action', arguments: { id: 'x' } }),
      });
      return consume(response);
    };

    results.push(
      await measure(`upstream tools/list x${args.servers} (direct)`, directList, timing),
    );
    results.push(await measure('upstream tools/call (direct)', directCall, timing));

    results.push(
      await measure(
        'aggregate tools/list',
        async () =>
          consume(
            await post(runtime, '/mcp', rpc('tools/list'), { ...auth, 'Mcp-Method': 'tools/list' }),
          ),
        timing,
      ),
    );
    results.push(
      await measure(
        'per-server tools/list',
        async () =>
          consume(
            await post(runtime, '/mcp/bench-0', rpc('tools/list'), {
              ...auth,
              'Mcp-Method': 'tools/list',
            }),
          ),
        timing,
      ),
    );
    results.push(
      await measure(
        'aggregate tools/call',
        async () => {
          const call = gatewayCall();
          return consume(await post(runtime, '/mcp', call.body, { ...auth, ...call.headers }));
        },
        timing,
      ),
    );
    results.push(
      await measure(
        'control GET /servers',
        async () => consume(await control(runtime, controlKey, 'GET', '/api/v1/servers')),
        timing,
      ),
    );
    results.push(
      await measure(
        'control GET /overview',
        async () => consume(await control(runtime, controlKey, 'GET', '/api/v1/overview')),
        timing,
      ),
    );

    if (args.mode === 'compact') {
      const search = (params: Record<string, unknown>): string =>
        rpc('tools/call', { name: 'search', arguments: params });
      const searchHeaders = callHeaders('search');
      results.push(
        await measure(
          'compact search servers',
          async () =>
            consume(
              await post(runtime, '/mcp', search({ action: 'servers' }), {
                ...auth,
                ...searchHeaders,
              }),
            ),
          timing,
        ),
      );
      results.push(
        await measure(
          'compact search find',
          async () =>
            consume(
              await post(
                runtime,
                '/mcp',
                search({ action: 'find', query: 'filter archived resources' }),
                { ...auth, ...searchHeaders },
              ),
            ),
          timing,
        ),
      );
      results.push(
        await measure(
          'compact search describe',
          async () =>
            consume(
              await post(runtime, '/mcp', search({ action: 'describe', tool: targetTool }), {
                ...auth,
                ...searchHeaders,
              }),
            ),
          timing,
        ),
      );
    }

    // Concurrency: same upstream, one connection slot by default. The number
    // shows queueing, not throughput of a parallel service.
    const batchName = `tools/call x${args.concurrency} concurrent`;
    const batchSelected =
      process.env.BENCH_ONLY === undefined || batchName.includes(process.env.BENCH_ONLY);
    const batch = async (): Promise<number> => {
      const started = performance.now();
      await Promise.all(
        Array.from({ length: args.concurrency }, () => {
          const call = gatewayCall();
          return post(runtime, '/mcp', call.body, { ...auth, ...call.headers });
        }),
      );
      return performance.now() - started;
    };
    const batchSamples: number[] = [];
    if (batchSelected) {
      for (let index = 0; index < 20; index += 1) await batch();
      for (let index = 0; index < 30; index += 1) batchSamples.push(await batch());
    }
    results.push(summarize(batchName, 0, batchSamples, { concurrency: args.concurrency }));
  } finally {
    await runtime.close();
    await upstreams.close();
  }

  report(args, results, { bootMs, seedMs });
}

function report(args: Args, results: Sample[], meta: { bootMs: number; seedMs: number }): void {
  const lines: string[] = [];
  lines.push('');
  lines.push(`# gateway benchmark — ${args.label}`);
  lines.push(
    `mode=${args.mode} servers=${args.servers} tools/server=${args.tools} ` +
      `iterations=${args.iterations} warmup=${args.warmup}`,
  );
  lines.push(
    `cold boot ${meta.bootMs.toFixed(1)} ms · seeding ${args.servers} servers ${meta.seedMs.toFixed(0)} ms`,
  );
  lines.push('');
  lines.push('| scenario | p50 ms | p95 ms | p99 ms | mean ms | bytes |');
  lines.push('| --- | ---: | ---: | ---: | ---: | ---: |');
  const payload: Record<string, unknown> = { args, meta, scenarios: [] };
  for (const item of results) {
    if (item.samples.length === 0) continue;
    const sorted = [...item.samples].sort((left, right) => left - right);
    const mean = item.samples.reduce((sum, value) => sum + value, 0) / item.samples.length;
    const row = {
      name: item.name,
      p50: percentile(sorted, 50),
      p95: percentile(sorted, 95),
      p99: percentile(sorted, 99),
      mean,
      min: sorted[0] ?? 0,
      max: sorted[sorted.length - 1] ?? 0,
      bytes: item.bytes,
      extra: item.extra ?? null,
    };
    lines.push(
      `| ${row.name} | ${row.p50.toFixed(2)} | ${row.p95.toFixed(2)} | ${row.p99.toFixed(2)} | ` +
        `${row.mean.toFixed(2)} | ${row.bytes} |`,
    );
    (payload.scenarios as unknown[]).push(row);
  }
  lines.push('');
  console.log(lines.join('\n'));

  if (args.json !== undefined) {
    const target = resolve(args.json);
    mkdirSync(dirname(target), { recursive: true });
    writeFileSync(target, `${JSON.stringify(payload, null, 2)}\n`);
    console.log(`wrote ${target}`);
  }
}

await main();
