#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { Command } from 'commander';
import { chmodSync, copyFileSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { homedir, hostname } from 'node:os';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { z } from 'zod';
import { serveStdio } from '@modelcontextprotocol/server/stdio';
import { ControlClient } from '../control/client.js';
import type { McpToolMode } from '../config.js';
import { stdioTransportSchema } from '../domain/models.js';
import { launchEnvironment, spawnStdioServer } from '../node/launch.js';
import { prepareLocalGateway, startLocalGateway } from '../node/local-gateway.js';
import { readNodeStatus } from '../node/status.js';
import { reportNodeStatus } from '../node/report.js';
import { adoptCliCredentials } from './adopt.js';
import { listHarnesses, runHarnessImport } from './harness.js';
import { MCP_CALL_EXIT, renderResultAsText, runMcpCall } from './mcp-call.js';
import { migrateConfiguration } from './migrate.js';

function packageVersion(): string {
  let directory = dirname(fileURLToPath(import.meta.url));
  for (;;) {
    try {
      return (
        JSON.parse(readFileSync(resolve(directory, 'package.json'), 'utf8')) as { version: string }
      ).version;
    } catch {
      const parent = dirname(directory);
      if (parent === directory) return '0.0.0';
      directory = parent;
    }
  }
}

const localConfigSchema = z.object({
  url: z.url().superRefine((value, context) => {
    const url = new URL(value);
    if (
      (url.protocol !== 'http:' && url.protocol !== 'https:') ||
      url.pathname !== '/' ||
      url.search !== '' ||
      url.hash !== '' ||
      url.username !== '' ||
      url.password !== ''
    ) {
      context.addIssue({
        code: 'custom',
        message: 'ToolHome URL must be an HTTP(S) origin',
      });
    }
  }),
  controlKey: z.string().min(1),
  /** Node label whose servers this machine launches with `toolhome mcp stdio`. */
  nodeId: z.string().min(1).max(64).optional(),
});

interface GlobalOptions {
  url?: string;
  key?: string;
  output: 'human' | 'json';
}

const program = new Command()
  .name('toolhome')
  .description('Complete CLI for the ToolHome Control API')
  .version(packageVersion())
  .option('--url <url>', 'ToolHome base URL')
  .option('--key <key>', 'Control API key')
  .option('--output <format>', 'human or json', parseOutput, 'human');

const server = program.command('server').description('Manage MCP servers');
server.command('list').action(run((client) => client.request('GET', '/api/v1/servers')));
server
  .command('get <id>')
  .action(run((client, id: string) => client.request('GET', `/api/v1/servers/${id}`)));
server
  .command('add <file>')
  .description('Create from a JSON file or - for stdin')
  .action(run((client, file: string) => client.request('POST', '/api/v1/servers', readJson(file))));
server
  .command('update <id> <file>')
  .action(
    run((client, id: string, file: string) =>
      client.request('PATCH', `/api/v1/servers/${id}`, readJson(file)),
    ),
  );
server
  .command('delete <id>')
  .action(run((client, id: string) => client.request('DELETE', `/api/v1/servers/${id}`)));
for (const action of ['test', 'enable', 'disable', 'refresh', 'restart']) {
  server
    .command(`${action} <id>`)
    .action(run((client, id: string) => client.request('POST', `/api/v1/servers/${id}/${action}`)));
}
for (const view of ['capabilities', 'status', 'logs', 'endpoint']) {
  server
    .command(`${view} <id>`)
    .action(run((client, id: string) => client.request('GET', `/api/v1/servers/${id}/${view}`)));
}

const cli = program.command('cli').description('Manage and run CLIs hosted on the ToolHome server');
cli
  .command('list')
  .description('List registered hosted CLIs')
  .action(run((client) => client.request('GET', '/api/v1/clis')));
cli
  .command('get <id>')
  .description('Show a hosted CLI record')
  .action(run((client, id: string) => client.request('GET', `/api/v1/clis/${id}`)));
cli
  .command('add <file>')
  .description('Register a hosted CLI from a JSON file or - for stdin')
  .action(run((client, file: string) => client.request('POST', '/api/v1/clis', readJson(file))));
cli
  .command('adopt [slug]')
  .description('Move a locally authenticated CLI login into this ToolHome instance')
  .option('--to <url>', 'target instance URL (default: the configured instance)')
  .option('--to-key <key>', 'target Control Key')
  .option('--dry-run', 'report what would be handed over without doing it')
  .option('--force', 'hand the credential over even when the instance already has a login')
  .action(
    run(
      async (
        client,
        slug: string | undefined,
        options: { to?: string; toKey?: string; dryRun?: boolean; force?: boolean },
      ) => {
        const target = targetClient(client, options);
        return adoptCliCredentials(target, {
          ...(slug === undefined ? {} : { slugs: [slug] }),
          dryRun: options.dryRun === true,
          force: options.force === true,
          log: (line) => process.stderr.write(`${line}\n`),
        });
      },
    ),
  );
cli
  .command('export-state <slug>')
  .description('Write a hosted CLI container volume to a file (or - for stdout)')
  .requiredOption('--volume <name>', 'declared volume name, e.g. toolhome-gh-cli-state')
  .option('--to <url>', 'instance URL (default: the configured instance)')
  .option('--to-key <key>', 'Control Key for --to')
  .action(
    run(
      async (
        client,
        slug: string,
        options: { volume: string; to?: string; toKey?: string },
      ) => {
        const exported = z
          .object({ archive: z.string(), bytes: z.number() })
          .parse(
            await targetClient(client, options).request(
              'GET',
              `/api/v1/clis/${encodeURIComponent(slug)}/state?volume=${encodeURIComponent(options.volume)}`,
              undefined,
              120_000,
            ),
          );
        return exported;
      },
    ),
  );
cli
  .command('import-state <slug> <file>')
  .description('Replace a hosted CLI container volume from a file written by export-state')
  .requiredOption('--volume <name>', 'declared volume name, e.g. toolhome-gh-cli-state')
  .option('--to <url>', 'instance URL (default: the configured instance)')
  .option('--to-key <key>', 'Control Key for --to')
  .action(
    run(
      async (
        client,
        slug: string,
        file: string,
        options: { volume: string; to?: string; toKey?: string },
      ) => {
        const body = readJson(file) as { archive?: unknown };
        if (typeof body.archive !== 'string') {
          throw new Error('The file must be the output of `toolhome cli export-state`');
        }
        return targetClient(client, options).request(
          'POST',
          `/api/v1/clis/${encodeURIComponent(slug)}/state?volume=${encodeURIComponent(options.volume)}`,
          { archive: body.archive },
          120_000,
        );
      },
    ),
  );
cli
  .command('sync')
  .description('Adopt every locally authenticated CLI this instance has installed')
  .option('--to <url>', 'target instance URL (default: the configured instance)')
  .option('--to-key <key>', 'target Control Key')
  .option('--dry-run', 'report what would be handed over without doing it')
  .option('--force', 'hand credentials over even when the instance already has a login')
  .action(
    run(
      async (
        client,
        options: { to?: string; toKey?: string; dryRun?: boolean; force?: boolean },
      ) => {
        const target = targetClient(client, options);
        return adoptCliCredentials(target, {
          dryRun: options.dryRun === true,
          force: options.force === true,
          log: (line) => process.stderr.write(`${line}\n`),
        });
      },
    ),
  );
cli
  .command('update <id> <file>')
  .description('Update a hosted CLI from a JSON file or - for stdin')
  .action(
    run((client, id: string, file: string) =>
      client.request('PATCH', `/api/v1/clis/${id}`, readJson(file)),
    ),
  );
cli
  .command('delete <id>')
  .description('Delete a hosted CLI record')
  .action(run((client, id: string) => client.request('DELETE', `/api/v1/clis/${id}`)));
cli
  .command('enable <id>')
  .description('Enable a hosted CLI')
  .action(
    run((client, id: string) => client.request('PATCH', `/api/v1/clis/${id}`, { enabled: true })),
  );
cli
  .command('disable <id>')
  .description('Disable a hosted CLI')
  .action(
    run((client, id: string) => client.request('PATCH', `/api/v1/clis/${id}`, { enabled: false })),
  );
cli
  .command('status <slug>')
  .description('Probe a hosted CLI (installed/version/loggedIn)')
  .action(run((client, slug: string) => client.request('GET', `/cli/${slug}/status`)));
cli
  .command('exec <slug> [args...]')
  .description('Run a hosted CLI; args are passed verbatim as argv (never through a shell)')
  .option('--stdin <text>', 'feed text to the remote process stdin')
  .option('--stdin-file <path>', 'feed a file (or - for this terminal) to remote stdin')
  .option(
    '--timeout <ms>',
    'kill the remote process after this many milliseconds',
    parsePositiveInt,
  )
  .option('--max-output-bytes <bytes>', 'cap output for this invocation', parsePositiveInt)
  .action(
    run(
      async (
        client,
        slug: string,
        args: string[],
        options: {
          stdin?: string;
          stdinFile?: string;
          timeout?: number;
          maxOutputBytes?: number;
        },
      ) => {
        if (args.length === 0) throw new Error('At least one argv token is required');
        if (options.stdin !== undefined && options.stdinFile !== undefined) {
          throw new Error('--stdin and --stdin-file are mutually exclusive');
        }
        let stdin: string | null | undefined;
        if (options.stdin !== undefined) {
          stdin = options.stdin;
        } else if (options.stdinFile === '-') {
          stdin = readFileSync(0, 'utf8');
        } else if (options.stdinFile !== undefined) {
          stdin = readFileSync(resolve(options.stdinFile), 'utf8');
        }

        const output = program.opts<GlobalOptions>().output;
        const abort = new AbortController();
        const onSignal = (): void => abort.abort();
        process.once('SIGINT', onSignal);
        process.once('SIGTERM', onSignal);
        let outcome;
        try {
          outcome = await client.execStream(
            slug,
            {
              argv: args,
              stdin,
              ...(options.timeout === undefined ? {} : { timeoutMs: options.timeout }),
              ...(options.maxOutputBytes === undefined
                ? {}
                : { maxOutputBytes: options.maxOutputBytes }),
            },
            (frame) => {
              if (output === 'json') {
                print(frame, 'json');
              } else if (frame.type === 'stdout') {
                process.stdout.write(frame.data);
              } else if (frame.type === 'stderr') {
                process.stderr.write(frame.data);
              }
            },
            abort.signal,
          );
        } finally {
          process.removeListener('SIGINT', onSignal);
          process.removeListener('SIGTERM', onSignal);
        }
        if (output === 'json') {
          print(outcome, 'json');
        } else {
          if (outcome.result === 'timeout') {
            process.stderr.write(`\ntimed out after ${outcome.durationMs}ms\n`);
          }
          if (outcome.truncated) {
            process.stderr.write('\noutput truncated by the configured limit\n');
          }
        }
        process.exitCode = outcome.result === 'ok' ? 0 : 1;
      },
    ),
  );

const runtimeSchema = z.object({
  slug: z.string(),
  kind: z.enum(['remote', 'home', 'node']),
  nodeId: z.string().nullable(),
  transport: stdioTransportSchema,
  credentialEnv: z.record(z.string(), z.string()),
});

const serverListSchema = z.array(z.object({ id: z.uuid(), slug: z.string() }));

/**
 * `launch` is the thinnest way to reach a server that must run on this machine:
 * any MCP client configures `command: toolhome, args: [mcp, launch, <slug>]` and
 * gets the real process, its credentials, and its original tool names.
 */
const mcp = program.command('mcp').description('Run MCP servers that are placed on this machine');
mcp
  .command('launch <slug>')
  .description('Spawn a stdio server with its stored credential, then hand over this process')
  .action(
    run(async (client, slug: string) => {
      const servers = serverListSchema.parse(await client.request('GET', '/api/v1/servers'));
      const server = servers.find((candidate) => candidate.slug === slug);
      if (server === undefined) throw new Error(`Unknown server: ${slug}`);
      const runtime = runtimeSchema.parse(
        await client.request('GET', `/api/v1/servers/${server.id}/runtime`),
      );
      process.exitCode = await spawnStdioServer({
        command: runtime.transport.command,
        args: runtime.transport.args,
        ...(runtime.transport.cwd === undefined ? {} : { cwd: runtime.transport.cwd }),
        env: launchEnvironment(runtime.transport.env, runtime.credentialEnv),
      });
      return undefined;
    }),
  );
mcp
  .command('stdio')
  .description('Serve every node-placed server for this machine over one stdio connection')
  .option(
    '--node <id>',
    'node label whose servers this machine runs (default: nodeId in the local config, else the hostname)',
  )
  .option(
    '--tool-mode <mode>',
    'tool exposure for this entry: full or compact (default: full)',
    parseToolMode,
    'full',
  )
  .action(
    run(async (client, options: { node?: string; toolMode: McpToolMode }) => {
      const nodeId = options.node ?? loadLocalConfig()?.nodeId ?? (hostname().split('.')[0] || '');
      if (nodeId === '') {
        throw new Error('Could not determine a node label; pass --node <id>');
      }
      const storePath = resolve(dirname(configPath()), 'node.sqlite');
      const gateway = await startLocalGateway({
        client,
        nodeId,
        storePath,
        toolMode: options.toolMode,
      });
      process.stderr.write(
        `toolhome: serving node "${nodeId}" over stdio — end the stream to stop\n`,
      );
      // The host cannot measure a server placed on this machine, so it is told.
      // A failed report never takes the data plane down.
      const publish = async (): Promise<void> => {
        try {
          await reportNodeStatus(client, readNodeStatus({ nodeId, storePath }));
        } catch (error) {
          process.stderr.write(
            `toolhome: node report failed: ${error instanceof Error ? error.message : String(error)}\n`,
          );
        }
      };
      await publish();
      const reporter = setInterval(() => void publish(), 60_000);
      reporter.unref();
      // Children are killed when the client closes its side, and on signals, so a
      // session ending never orphans the servers it launched.
      const handle = serveStdio(() => gateway.serverFactory(), { legacy: 'serve' });
      let stopped = false;
      const stop = async (): Promise<void> => {
        if (stopped) return;
        stopped = true;
        clearInterval(reporter);
        // Closing waits on children, the recorder and the local mirror; bound it,
        // because a shutdown that hangs leaves a process holding node.sqlite that
        // only SIGKILL can remove — the client has already given up by then.
        const deadline = setTimeout(() => process.exit(0), 5_000);
        deadline.unref();
        // Children first: they leak if the process exits before they are reaped.
        await gateway.close().catch(() => undefined);
        await handle.close().catch(() => undefined);
        clearTimeout(deadline);
        process.exit(0);
      };
      process.stdin.on('end', () => void stop());
      process.stdin.on('close', () => void stop());
      process.once('SIGINT', () => void stop());
      process.once('SIGTERM', () => void stop());
      return undefined;
    }),
  );

const node = program.command('node').description('Inspect MCP servers placed on this machine');
node
  .command('report')
  .description('Publish this machine\'s view of its servers to the host (state, launch probe, tools)')
  .option('--node <id>', 'node label (default: nodeId in the local config, else the hostname)')
  .action(
    run(async (client, options: { node?: string }) => {
      const nodeId = options.node ?? loadLocalConfig()?.nodeId ?? (hostname().split('.')[0] || '');
      if (nodeId === '') {
        throw new Error('Could not determine a node label; pass --node <id>');
      }
      return reportNodeStatus(
        client,
        readNodeStatus({ nodeId, storePath: resolve(dirname(configPath()), 'node.sqlite') }),
      );
    }),
  );
node
  .command('status')
  .description('Show the local health of the servers placed on this machine')
  .option('--check', 'reconnect to each enabled server now and refresh its capabilities')
  .option('--node <id>', 'node label (default: nodeId in the local config, else the hostname)')
  .action(
    run(async (client, options: { check?: boolean; node?: string }) => {
      const nodeId = options.node ?? loadLocalConfig()?.nodeId ?? (hostname().split('.')[0] || '');
      if (nodeId === '') {
        throw new Error('Could not determine a node label; pass --node <id>');
      }
      const mirrorPath = resolve(dirname(configPath()), 'node.sqlite');
      if (options.check !== true) {
        // Mirror-only: no network, no spawned children.
        return readNodeStatus({ nodeId, storePath: mirrorPath });
      }
      const runtime = await prepareLocalGateway({ client, nodeId, storePath: mirrorPath });
      const check = await runtime.discoverSnapshots(true);
      const report = readNodeStatus({ nodeId, storePath: mirrorPath });
      await runtime.close();
      return { ...report, check };
    }),
  );

const credential = program
  .command('credential')
  .description('Manage encrypted upstream credentials');
credential.command('list').action(run((client) => client.request('GET', '/api/v1/credentials')));
credential
  .command('get <id>')
  .action(run((client, id: string) => client.request('GET', `/api/v1/credentials/${id}`)));
credential
  .command('add <file>')
  .action(
    run((client, file: string) => client.request('POST', '/api/v1/credentials', readJson(file))),
  );
credential
  .command('update <id> <file>')
  .action(
    run((client, id: string, file: string) =>
      client.request('PATCH', `/api/v1/credentials/${id}`, readJson(file)),
    ),
  );
credential
  .command('delete <id>')
  .action(run((client, id: string) => client.request('DELETE', `/api/v1/credentials/${id}`)));
for (const action of ['test', 'revoke']) {
  credential
    .command(`${action} <id>`)
    .action(
      run((client, id: string) => client.request('POST', `/api/v1/credentials/${id}/${action}`)),
    );
}
credential
  .command('authorize <name>')
  .description('Authorize an OAuth credential by name, open the browser, and wait for the result')
  .option('--server <name>', 'associated remote MCP server (slug or name)')
  .option('--force', 'force a new authorization grant')
  .option('--no-open', 'do not open the browser automatically')
  .option('--no-wait', 'print the authorization URL and exit without waiting')
  .option('--timeout <seconds>', 'how long to wait for authorization', parsePositiveInt, 600)
  .action(
    run(async (client, name: string, options: AuthorizeOptions) => {
      const credentials = (await client.request(
        'GET',
        '/api/v1/credentials',
      )) as CredentialSummary[];
      const credential = resolveCredential(credentials, name);
      const servers = (await client.request('GET', '/api/v1/servers')) as ServerSummary[];
      const bound = servers.filter((server) => server.credentialId === credential.id);
      let serverId: string | undefined;
      if (options.server) {
        const server = resolveServer(servers, options.server);
        if (server.credentialId !== credential.id) {
          throw new Error(`Server "${options.server}" is not attached to credential "${name}"`);
        }
        serverId = server.id;
      } else if (bound.length === 1 && bound[0] !== undefined) {
        serverId = bound[0].id;
      } else if (bound.length === 0) {
        throw new Error(`Credential "${name}" is not attached to any server; pass --server`);
      } else {
        throw new Error(
          `Credential "${name}" is attached to ${bound.length} servers; pass --server to disambiguate`,
        );
      }

      const result = (await client.request(
        'POST',
        `/api/v1/credentials/${credential.id}/authorize`,
        {
          serverId,
          force: options.force ?? false,
        },
      )) as { status: string; authorizationUrl?: string };

      if (program.opts<GlobalOptions>().output === 'json') {
        print(result, program.opts<GlobalOptions>().output);
      }

      if (result.status === 'authorized') {
        process.stdout.write(`✓ "${credential.name}" is already authorized.\n`);
        return;
      }

      const authorizationUrl = result.authorizationUrl;
      if (!authorizationUrl) {
        throw new Error(`Authorization did not return a URL (status "${result.status}")`);
      }

      if (options.open) {
        process.stdout.write(`Opening browser for "${credential.name}"...\n`);
        openUrl(authorizationUrl);
        process.stdout.write(`If the browser did not open, visit:\n  ${authorizationUrl}\n`);
      } else {
        process.stdout.write(
          `Visit this URL to authorize "${credential.name}":\n  ${authorizationUrl}\n`,
        );
      }

      if (!options.wait) return;

      const timeoutSeconds = options.timeout ?? 600;
      process.stdout.write(
        `Waiting for authorization to complete (up to ${timeoutSeconds}s). Press Ctrl+C to cancel...\n`,
      );
      const deadline = Date.now() + timeoutSeconds * 1_000;
      for (;;) {
        await sleep(2_000);
        if (Date.now() > deadline) {
          process.stdout.write(
            `✗ Timed out after ${timeoutSeconds}s with no authorization.\n` +
              `If you haven't finished yet, open the URL above or re-run this command.\n`,
          );
          process.exitCode = 1;
          return;
        }
        const current = (await client.request(
          'GET',
          `/api/v1/credentials/${credential.id}`,
        )) as CredentialSummary;
        if (current.status !== 'pending') {
          if (current.status === 'ready') {
            process.stdout.write(`✓ "${credential.name}" authorized successfully.\n`);
          } else {
            process.stdout.write(`✗ Authorization ended with status "${current.status}".\n`);
            process.exitCode = 1;
          }
          return;
        }
      }
    }),
  );

mountKeyCommands(program, 'control-key', 'control-keys');
mountKeyCommands(program, 'access-key', 'access-keys');

program
  .command('capability <server-id>')
  .description('Show a server capability snapshot')
  .action(run((client, id: string) => client.request('GET', `/api/v1/servers/${id}/capabilities`)));

const config = program.command('config').description('Import and export configuration');
config
  .command('export [file]')
  .option('--include-secrets', 'include plaintext credential secrets for a restorable backup')
  .action(
    run(async (client, file: string | undefined, options: { includeSecrets?: boolean }) => {
      const includeSecrets = options.includeSecrets ?? false;
      if (includeSecrets && !file) {
        throw new Error('--include-secrets requires a destination file');
      }
      const value = await client.request(
        'GET',
        `/api/v1/config/export?includeSecrets=${includeSecrets ? 'true' : 'false'}`,
      );
      if (file) {
        const destination = resolve(file);
        writeFileSync(destination, `${JSON.stringify(value, null, 2)}\n`, { mode: 0o600 });
        chmodSync(destination, 0o600);
        return { written: destination, secretsIncluded: includeSecrets };
      }
      return value;
    }),
  );
config
  .command('import <file>')
  .description('Apply a configuration export; --mode merge keeps records the target already has')
  .option('--mode <mode>', 'create or merge', 'create')
  .option('--upsert', 'update records the target already has (merge mode)')
  .option('--dry-run', 'report what would change without writing anything')
  .action(
    run((client, file: string, options: { mode: string; upsert?: boolean; dryRun?: boolean }) =>
      client.request('POST', '/api/v1/config/import', {
        ...(readJson(file) as Record<string, unknown>),
        mode: options.mode,
        upsert: options.upsert === true,
        dryRun: options.dryRun === true,
      }),
    ),
  );
config
  .command('import-harness <file>')
  .description(
    'Import a harness config (JSON mcpServers or TOML mcp_servers); secrets become encrypted credentials',
  )
  .option('--preview', 'show what would be imported without writing anything')
  .option('--upsert', 'update existing servers (transport/env) instead of reporting conflicts')
  .option('--node <id>', 'place stdio entries on this node label instead of the ToolHome host')
  .action(
    run((client, file: string, options: { preview?: boolean; upsert?: boolean; node?: string }) => {
      const text = file === '-' ? readFileSync(0, 'utf8') : readFileSync(resolve(file), 'utf8');
      return client.request('POST', '/api/v1/config/import-harness', {
        text,
        preview: options.preview ?? false,
        ...(options.upsert ? { mode: 'upsert' } : {}),
        ...(options.node === undefined ? {} : { node: options.node }),
      });
    }),
  );

const harness = program
  .command('harness')
  .description('Move the MCP servers of local harness configs onto this instance');
harness
  .command('list')
  .description('List known harness configs and whether they exist on this machine')
  .action(
    run(() =>
      listHarnesses(process.env, homedir()).map((entry) => ({
        ...entry,
        exists: entry.path !== null,
      })),
    ),
  );
harness
  .command('import [files...]')
  .description(
    'Read harness configs (JSON mcpServers or TOML mcp_servers), import their servers, verify, and print the /mcp snippet',
  )
  .option('--harness <id...>', 'known harness to read (claude, claude-desktop, cursor, codex, grok, pi, vscode)')
  .option('--node <id>', 'place stdio entries on this node label instead of the ToolHome host')
  .option('--preview', 'show what would be imported without writing anything')
  .option('--upsert', 'update existing servers instead of reporting conflicts')
  .option('--write-back', 'replace the migrated entries in each harness file with one /mcp entry')
  .option('--include-gateways', 'import another ToolHome instance endpoint instead of leaving it out')
  .option('--issue-access-key <name>', 'issue an MCP Access Key for the harness entry')
  .action(
    run(
      async (
        client,
        files: string[],
        options: {
          harness?: string[];
          node?: string;
          preview?: boolean;
          upsert?: boolean;
          writeBack?: boolean;
          issueAccessKey?: string;
          includeGateways?: boolean;
        },
      ) => {
        const connection = resolveConnection(program.opts<GlobalOptions>());
        return runHarnessImport(
          {
            client,
            baseUrl: connection.url,
            readFile: (path) => readFileSync(resolve(path), 'utf8'),
            writeFile: (path, text) => {
              writeFileSync(path, text, { mode: 0o600 });
              chmodSync(path, 0o600);
            },
            backup: (path) => {
              const stamp = new Date().toISOString().replace(/[-:T]/g, '').slice(0, 14);
              const target = `${path}.bak-${stamp}`;
              copyFileSync(path, target);
              chmodSync(target, 0o600);
              return target;
            },
            env: process.env,
            home: homedir(),
            log: (line) => process.stderr.write(`${line}\n`),
          },
          {
            files,
            harnesses: options.harness ?? [],
            nodeId: options.node ?? null,
            preview: options.preview === true,
            writeBack: options.writeBack === true,
            issueAccessKey: options.issueAccessKey ?? null,
            mode: options.upsert === true ? 'upsert' : 'create',
            includeGateways: options.includeGateways === true,
          },
        );
      },
    ),
  );

program
  .command('migrate')
  .description('Copy this instance into another ToolHome instance (both planes)')
  .requiredOption('--to <url>', 'target instance URL')
  .requiredOption('--to-key <key>', 'target Control Key')
  .option('--planes <planes>', 'mcp, cli or both', 'mcp,cli')
  .option('--dry-run', 'report what would change without writing to the target')
  .option('--with-state', 'move each hosted CLI state volume, including its login')
  .option('--reset-oauth-clients', 'clear OAuth client registrations bound to this origin')
  .option('--issue-access-key <name>', 'issue an MCP Access Key on the target and print it')
  .action(
    run(
      async (
        client,
        options: {
          to: string;
          toKey: string;
          planes: string;
          dryRun?: boolean;
          withState?: boolean;
          resetOauthClients?: boolean;
          issueAccessKey?: string;
        },
      ) => {
        const planes = options.planes
          .split(',')
          .map((plane) => plane.trim())
          .filter((plane) => plane !== '');
        for (const plane of planes) {
          if (plane !== 'mcp' && plane !== 'cli') {
            throw new Error(`Unknown plane "${plane}"; use mcp, cli or both`);
          }
        }
        const connection = resolveConnection(program.opts<GlobalOptions>());
        const target = new ControlClient(new URL(options.to), options.toKey);
        const report = await migrateConfiguration(client, target, {
          planes: { mcp: planes.includes('mcp'), cli: planes.includes('cli') },
          dryRun: options.dryRun === true,
          withState: options.withState === true,
          resetOauthClients: options.resetOauthClients === true,
          ...(options.issueAccessKey === undefined
            ? {}
            : { accessKeyName: options.issueAccessKey }),
          targetUrl: options.to,
          log: (line) => process.stderr.write(`${line}\n`),
        });
        process.stderr.write(`source ${connection.url} → target ${options.to}\n`);
        return report;
      },
    ),
  );

const endpoint = program.command('endpoint').description('Print standard MCP endpoints');
endpoint
  .command('aggregate')
  .action(run((client) => client.request('GET', '/api/v1/endpoints/aggregate')));
endpoint
  .command('server <id>')
  .action(run((client, id: string) => client.request('GET', `/api/v1/servers/${id}/endpoint`)));

const market = program
  .command('market')
  .description('Browse and install MCP servers and hosted CLIs from the catalog');
market
  .command('list')
  .description('List catalog entries with install status')
  .action(run((client) => client.request('GET', '/api/v1/market')));
market
  .command('registry [query]')
  .description(
    'Search the official MCP Registry (read-only; previews the registry wording and never installs)',
  )
  .option('--limit <count>', 'maximum records to return (1-100)', '20')
  .option('--name <name>', 'fetch one registry record by its exact name')
  .action(
    run(async (client, query: string | undefined, options: { limit: string; name?: string }) => {
      if (options.name !== undefined) {
        return client.request(
          'GET',
          `/api/v1/market/registry/preview?name=${encodeURIComponent(options.name)}`,
        );
      }
      const limit = Number(options.limit);
      if (!Number.isFinite(limit) || limit < 1) {
        throw new Error('--limit must be a positive number');
      }
      return client.request(
        'GET',
        `/api/v1/market/registry?query=${encodeURIComponent(query ?? '')}&limit=${Math.trunc(limit)}`,
      );
    }),
  );
market
  .command('install <id>')
  .description('Install a catalog entry (fill required values with --set KEY=value)')
  .option('--set <value>', 'set a value as KEY=value (repeatable)', collectValues, {})
  .action(
    run(async (client, id: string, options: { set: Record<string, string> }) => {
      const started = (await client.request('POST', `/api/v1/market/${id}/install`, {
        values: options.set,
      })) as { jobId: string; status: string; actionUrl?: string };
      if (started.status === 'awaiting_secret' && started.actionUrl) {
        process.stdout.write(
          `This entry needs a secret. Open this one-time URL in your browser to continue:\n${started.actionUrl}\n`,
        );
      }
      for (;;) {
        const job = (await client.request('GET', `/api/v1/market/install/${started.jobId}`)) as {
          status: string;
          step: string;
          result?: unknown;
          error?: string;
        };
        if (job.status !== 'installing') {
          if (job.status === 'failed') throw new Error(job.error ?? 'Install failed');
          if (job.status === 'awaiting_secret') {
            process.stdout.write('\rwaiting for secret in browser…   ');
          } else {
            return job.result;
          }
        }
        process.stdout.write(`\rinstalling: ${job.step}…   `);
        await sleep(1500);
      }
    }),
  );
market
  .command('uninstall <id>')
  .description('Remove an installed catalog entry (MCP server or hosted CLI, and credential)')
  .action(run((client, id: string) => client.request('POST', `/api/v1/market/${id}/uninstall`)));
market
  .command('updates')
  .description('Compare installed versions against catalog pins and upstream')
  .action(run((client) => client.request('GET', '/api/v1/market/updates')));
market
  .command('update <id>')
  .description('Update an installed entry to the catalog pin (keeps credential, restarts server)')
  .action(
    run(async (client, id: string) => {
      const started = (await client.request('POST', `/api/v1/market/${id}/update`)) as {
        jobId: string | null;
        status: string;
      };
      if (started.status === 'up_to_date' || started.jobId === null) return started;
      for (;;) {
        const job = (await client.request('GET', `/api/v1/market/install/${started.jobId}`)) as {
          status: string;
          step: string;
          result?: unknown;
          error?: string;
        };
        if (job.status !== 'updating') {
          if (job.status === 'failed') throw new Error(job.error ?? 'Update failed');
          return job.result ?? job;
        }
        process.stdout.write(`\rupdating: ${job.step}…   `);
        await sleep(1500);
      }
    }),
  );

program.command('status').action(run((client) => client.request('GET', '/api/v1/overview')));
program.command('doctor').action(run((client) => client.request('GET', '/api/v1/diagnostics')));
program
  .command('events')
  .option('--limit <count>', 'maximum records', '100')
  .action(
    run((client, options: { limit: string }) =>
      client.request('GET', `/api/v1/events?limit=${encodeURIComponent(options.limit)}`),
    ),
  );

const calls = program.command('calls').description('Inspect tool call records (metadata only)');
calls
  .command('list')
  .description('List recent tool calls')
  .option('--limit <count>', 'maximum records', '50')
  .option('--server <id>', 'filter by server id')
  .option('--tool <name>', 'filter by upstream tool name')
  .option('--endpoint <type>', 'filter by endpoint (aggregate|individual)')
  .option('--status <status>', 'filter by status')
  .action(
    run((client, options: Record<string, string | undefined>) => {
      const query = new URLSearchParams();
      query.set('limit', String(options.limit));
      if (options.server) query.set('server_id', options.server);
      if (options.tool) query.set('tool', options.tool);
      if (options.endpoint) query.set('endpoint_type', options.endpoint);
      if (options.status) query.set('status', options.status);
      return client.request('GET', `/api/v1/calls?${query}`);
    }),
  );
calls
  .command('stats')
  .description('Show aggregate tool call statistics')
  .option('--server <id>', 'filter by server id')
  .option('--tool <name>', 'filter by upstream tool name')
  .option('--from <iso>', 'start time (ISO-8601)')
  .option('--to <iso>', 'end time (ISO-8601)')
  .action(
    run((client, options: Record<string, string | undefined>) => {
      const query = new URLSearchParams();
      if (options.server) query.set('server_id', options.server);
      if (options.tool) query.set('tool', options.tool);
      if (options.from) query.set('from', options.from);
      if (options.to) query.set('to', options.to);
      return client.request('GET', `/api/v1/calls/stats?${query}`);
    }),
  );

program
  .command('api <method> <path>')
  .description('Call any Control API operation')
  .option('--body <file>', 'JSON body file or - for stdin')
  .action(
    run((client, method: string, path: string, options: { body?: string }) =>
      client.request(
        method.toUpperCase(),
        path,
        options.body === undefined ? undefined : readJson(options.body),
      ),
    ),
  );

const auth = program.command('auth').description('Manage local CLI connection settings');
auth
  .command('login')
  // commander resolves `--url` after the subcommand to the root option, so
  // login's own flag never receives the value; fall back to the global one.
  .option('--url <url>')
  .requiredOption('--control-key <key>')
  .action((options: { url?: string; controlKey: string }) => {
    const url = options.url ?? program.opts<GlobalOptions>().url;
    if (!url) throw new Error("required option '--url <url>' not specified");
    // Logging in replaces the connection settings only: the node label decides
    // the local mirror's key, and dropping it silently broke `mcp stdio`.
    const existing = loadLocalConfig();
    const value = localConfigSchema.parse({
      url,
      controlKey: options.controlKey,
      ...(existing?.nodeId === undefined ? {} : { nodeId: existing.nodeId }),
    });
    const path = configPath();
    mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
    writeFileSync(path, `${JSON.stringify(value, null, 2)}\n`, { mode: 0o600 });
    chmodSync(path, 0o600);
    process.stdout.write(`Saved ${path}\n`);
  });
auth.command('logout').action(() => {
  const path = configPath();
  mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
  writeFileSync(path, '{}\n', { mode: 0o600 });
  chmodSync(path, 0o600);
  process.stdout.write(`Cleared ${path}\n`);
});

interface McpCallOptions {
  url?: string;
  accessKey?: string;
  server?: string;
  args?: string;
  argsStdin?: boolean;
  json?: boolean;
  timeoutMs?: string;
}

/**
 * A generic CLI entry point onto any MCP tool: a thin consumer of the `/mcp`
 * (or `/mcp/{slug}`) data plane, authenticated with an MCP Access Key — a
 * different credential from the Control Key every other subcommand here
 * uses, so this does not go through `run()`/`ControlClient` (which is
 * restricted to /api/v1 and /cli paths; see src/control/client.ts).
 *
 * Exit codes (see src/cli/mcp-call.ts#MCP_CALL_EXIT): 0 ok, 1 usage error,
 * 2 the tool itself reported `isError: true`, 3 transport/connect failure.
 */
program
  .command('mcp-call <tool>')
  .description('Call one MCP tool and print its result (exits 0/1/2/3)')
  .option('--server <slug>', 'call /mcp/{slug} instead of the aggregate /mcp endpoint')
  .option('--args <json>', 'tool arguments as a JSON object', '{}')
  .option('--args-stdin', 'read the JSON arguments object from stdin instead of --args')
  .option('--access-key <key>', 'MCP Access Key (default: $TOOLHOME_MCP_ACCESS_KEY)')
  .option('--timeout-ms <ms>', 'connection timeout in milliseconds', '30000')
  .option('--json', 'print the full CallToolResult as JSON instead of just its text content')
  .action(async (tool: string, options: McpCallOptions) => {
    const url = options.url ?? program.opts<GlobalOptions>().url ?? loadLocalConfig()?.url;
    if (url === undefined) {
      process.stderr.write("required option '--url <url>' not specified\n");
      process.exitCode = MCP_CALL_EXIT.usageError;
      return;
    }
    const accessKey = options.accessKey ?? process.env.TOOLHOME_MCP_ACCESS_KEY;
    if (accessKey === undefined) {
      process.stderr.write(
        '--access-key is required (or set TOOLHOME_MCP_ACCESS_KEY); this is an MCP Access Key, not a Control Key\n',
      );
      process.exitCode = MCP_CALL_EXIT.usageError;
      return;
    }
    const rawArgs = options.argsStdin === true ? readFileSync(0, 'utf8') : options.args ?? '{}';
    let args: Record<string, unknown>;
    try {
      const parsed: unknown = JSON.parse(rawArgs);
      if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
        throw new Error('arguments JSON must be an object');
      }
      args = parsed as Record<string, unknown>;
    } catch (error) {
      process.stderr.write(
        `could not parse tool arguments as a JSON object: ${error instanceof Error ? error.message : String(error)}\n`,
      );
      process.exitCode = MCP_CALL_EXIT.usageError;
      return;
    }
    const outcome = await runMcpCall({
      target: options.server === undefined ? 'aggregate' : { slug: options.server },
      tool,
      args,
      accessKey,
      url: new URL(url),
      timeoutMs: Number.parseInt(options.timeoutMs ?? '30000', 10),
    });
    if (outcome.errorMessage !== undefined) {
      process.stderr.write(`${outcome.errorMessage}\n`);
    }
    if (outcome.result !== null) {
      if (options.json === true) {
        process.stdout.write(`${JSON.stringify(outcome.result, null, 2)}\n`);
      } else {
        process.stdout.write(`${renderResultAsText(outcome.result)}\n`);
      }
    }
    process.exitCode = outcome.exitCode;
  });

await program.parseAsync(process.argv);

function mountKeyCommands(root: Command, name: string, path: string): void {
  const command = root.command(name);
  command.command('list').action(run((client) => client.request('GET', `/api/v1/${path}`)));
  command
    .command('create <name>')
    .action(
      run((client, keyName: string) =>
        client.request('POST', `/api/v1/${path}`, { name: keyName }),
      ),
    );
  command
    .command('revoke <id>')
    .action(run((client, id: string) => client.request('DELETE', `/api/v1/${path}/${id}`)));
}

function run<TArgs extends unknown[]>(
  action: (client: ControlClient, ...args: TArgs) => unknown | Promise<unknown>,
) {
  return async (...args: TArgs): Promise<void> => {
    try {
      const options = program.opts<GlobalOptions>();
      const connection = resolveConnection(options);
      const value = await action(
        new ControlClient(new URL(connection.url), connection.controlKey),
        ...args,
      );
      if (value !== undefined) print(value, options.output);
    } catch (error) {
      process.stderr.write(`${error instanceof Error ? error.message : String(error)}\n`);
      process.exitCode = 1;
    }
  };
}

/** Reuse the connection the command already resolved unless the caller names another instance. */
function targetClient(
  client: ControlClient,
  options: { to?: string; toKey?: string },
): ControlClient {
  if (options.to === undefined) return client;
  if (options.toKey === undefined) throw new Error('--to-key is required with --to');
  return new ControlClient(new URL(options.to), options.toKey);
}

function resolveConnection(options: GlobalOptions): z.infer<typeof localConfigSchema> {
  const stored = loadLocalConfig();
  return localConfigSchema.parse({
    url: options.url ?? process.env.TOOLHOME_URL ?? stored?.url,
    controlKey: options.key ?? process.env.TOOLHOME_CONTROL_KEY ?? stored?.controlKey,
  });
}

function loadLocalConfig(): z.infer<typeof localConfigSchema> | null {
  try {
    return localConfigSchema.parse(JSON.parse(readFileSync(configPath(), 'utf8')));
  } catch {
    // 0.4.0 moved the default location from ~/.config/mcp-home to ~/.config/toolhome;
    // read a pre-existing legacy config so saved logins survive the rename.
    if (process.env.TOOLHOME_CONFIG) return null;
    try {
      return localConfigSchema.parse(
        JSON.parse(readFileSync(resolve(homedir(), '.config', 'mcp-home', 'config.json'), 'utf8')),
      );
    } catch {
      return null;
    }
  }
}

function configPath(): string {
  return process.env.TOOLHOME_CONFIG ?? resolve(homedir(), '.config', 'toolhome', 'config.json');
}

function readJson(path: string): unknown {
  const text = path === '-' ? readFileSync(0, 'utf8') : readFileSync(resolve(path), 'utf8');
  return JSON.parse(text);
}

function print(value: unknown, output: 'human' | 'json'): void {
  process.stdout.write(`${JSON.stringify(value, null, output === 'json' ? 0 : 2)}\n`);
}

function parseOutput(value: string): 'human' | 'json' {
  return z.enum(['human', 'json']).parse(value);
}

function parseToolMode(value: string): McpToolMode {
  if (value === 'full' || value === 'compact') return value;
  throw new Error(`--tool-mode must be "full" or "compact", got "${value}"`);
}

interface AuthorizeOptions {
  server?: string;
  force?: boolean;
  open?: boolean;
  wait?: boolean;
  timeout?: number;
}

interface CredentialSummary {
  id: string;
  name: string;
  type: string;
  status: string;
}

interface ServerSummary {
  id: string;
  slug: string;
  name: string;
  credentialId: string | null;
}

function resolveCredential(credentials: CredentialSummary[], value: string): CredentialSummary {
  const byId = credentials.find((credential) => credential.id === value);
  if (byId) return byId;
  const exact = credentials.filter((credential) => credential.name === value);
  if (exact.length === 1 && exact[0] !== undefined) return exact[0];
  const loose = credentials.filter(
    (credential) => credential.name.toLowerCase() === value.toLowerCase(),
  );
  if (loose.length === 1 && loose[0] !== undefined) return loose[0];
  if (exact.length > 1) {
    throw new Error(
      `Multiple credentials named "${value}"; use a unique name or the credential id`,
    );
  }
  const names = credentials.map((credential) => credential.name).join(', ');
  throw new Error(`Credential "${value}" not found. Available credentials: ${names || '(none)'}`);
}

function resolveServer(servers: ServerSummary[], value: string): ServerSummary {
  const bySlug = servers.find((server) => server.slug === value);
  if (bySlug) return bySlug;
  const byId = servers.find((server) => server.id === value);
  if (byId) return byId;
  const byName = servers.filter((server) => server.name === value);
  if (byName.length === 1 && byName[0] !== undefined) return byName[0];
  if (byName.length > 1) {
    throw new Error(`Multiple servers named "${value}"; use a unique slug or the server id`);
  }
  const names = servers.map((server) => `${server.slug} (${server.name})`).join(', ');
  throw new Error(`Server "${value}" not found. Available servers: ${names || '(none)'}`);
}

function openUrl(url: string): void {
  const { platform } = process;
  let command: string;
  let args: string[];
  if (platform === 'darwin') {
    command = 'open';
    args = [url];
  } else if (platform === 'win32') {
    command = 'cmd';
    args = ['/c', 'start', '', url];
  } else {
    command = 'xdg-open';
    args = [url];
  }
  const child = spawn(command, args, { stdio: 'ignore', detached: true });
  child.on('error', () => {
    process.stdout.write(`Could not open the browser automatically. Visit:\n  ${url}\n`);
  });
  child.unref();
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function parsePositiveInt(value: string | number): number {
  const parsed = typeof value === 'number' ? value : Number.parseInt(value, 10);
  if (!Number.isInteger(parsed) || parsed < 1) {
    throw new Error(`Expected a positive integer, got "${value}"`);
  }
  return parsed;
}

function collectValues(value: string, previous: Record<string, string>): Record<string, string> {
  const index = value.indexOf('=');
  if (index <= 0) {
    throw new Error(`Expected KEY=value, got "${value}"`);
  }
  return { ...previous, [value.slice(0, index)]: value.slice(index + 1) };
}
