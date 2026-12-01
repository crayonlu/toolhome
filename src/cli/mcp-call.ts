import { Client, StreamableHTTPClientTransport, type FetchLike } from '@modelcontextprotocol/client';
import { CallToolResultSchema } from '@modelcontextprotocol/core';
import type { z } from 'zod';

export type CallToolResult = z.infer<typeof CallToolResultSchema>;

/**
 * `toolhome mcp-call` — a generic CLI entry point that calls one MCP tool and
 * exits, so an MCP server can be reached from anything that can run a CLI
 * (a Hosted CLI record, a shell script, another CLI-only harness) without
 * writing a wrapper MCP server per tool.
 *
 * This is the "CLI calls MCP" direction, not "MCP calls CLI": it is a plain
 * command with an argv contract (exit codes, stdout/stderr separation), and
 * it is a *consumer* of the aggregate `/mcp` endpoint like any other harness
 * — it does not reach into server internals. See
 * docs/cli-hosting-research.md section 2's closing note: "MCP adapts to the
 * CLI plane, never the reverse" — this command keeps MCP-calling logic
 * entirely in a CLI-shaped wrapper, and never teaches the CLI plane's own
 * models (CliRecord, allow-list) about MCP tool schemas.
 */

/** Exit codes, kept distinct so a caller can tell failure classes apart. */
export const MCP_CALL_EXIT = {
  /** `isError` was false (or absent) on the tool result. */
  ok: 0,
  /** Bad input to this command: unparseable JSON, missing args, bad flags. */
  usageError: 1,
  /** The MCP tool itself reported failure (`isError: true`). */
  toolError: 2,
  /** Could not complete the call at all: connect/auth/protocol failure. */
  transportError: 3,
} as const;

export interface McpCallInput {
  /** `/mcp` for the aggregate entry, or a server slug for `/mcp/{slug}`. */
  target: 'aggregate' | { slug: string };
  tool: string;
  /** Pre-parsed tool arguments; parsing JSON text is the caller's job. */
  args: Record<string, unknown>;
  accessKey: string;
  url: URL;
  /** Defaults to 30s, mirroring ControlClient's default request timeout. */
  timeoutMs?: number;
  /**
   * Override for the transport's HTTP fetch — production never sets this
   * (it defaults to the real global fetch); tests use it to reach an
   * in-process application without a real network listener, the same seam
   * `tests/support/mcp-client.ts` uses for other MCP-client tests here.
   */
  fetch?: FetchLike;
}

export interface McpCallOutcome {
  exitCode: number;
  result: CallToolResult | null;
  /** Set only on usage/transport failures; tool errors still carry `result`. */
  errorMessage?: string;
}

/**
 * Connect, call one tool, and disconnect. Never throws — every failure path
 * is reported through `McpCallOutcome` so the CLI action can map it to an
 * exit code and stderr text without a second layer of try/catch.
 */
export async function runMcpCall(input: McpCallInput): Promise<McpCallOutcome> {
  const path = input.target === 'aggregate' ? '/mcp' : `/mcp/${input.target.slug}`;
  const endpoint = new URL(path, input.url);
  const transport = new StreamableHTTPClientTransport(endpoint, {
    requestInit: { headers: { authorization: `Bearer ${input.accessKey}` } },
    ...(input.fetch === undefined ? {} : { fetch: input.fetch }),
  });
  const client = new Client(
    { name: 'toolhome-mcp-call', version: '0.1.0' },
    { capabilities: {}, versionNegotiation: { mode: { pin: '2026-07-28' } } },
  );
  try {
    await client.connect(transport, { timeout: input.timeoutMs ?? 30_000 });
  } catch (error) {
    return {
      exitCode: MCP_CALL_EXIT.transportError,
      result: null,
      errorMessage: `could not connect to ${endpoint.toString()}: ${describeError(error)}`,
    };
  }
  try {
    const result = await client.callTool(
      { name: input.tool, arguments: input.args },
      { allowInputRequired: false },
    );
    const callResult = result as CallToolResult;
    return { exitCode: classifyCallResult(callResult), result: callResult };
  } catch (error) {
    return {
      exitCode: MCP_CALL_EXIT.transportError,
      result: null,
      errorMessage: `tools/call failed: ${describeError(error)}`,
    };
  } finally {
    await client.close().catch(() => undefined);
  }
}

function describeError(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/**
 * The exit-code half of mapping a `CallToolResult` to CLI shape: `isError`
 * absent or false is success, `true` is the tool reporting its own failure.
 * Pulled out of `runMcpCall` so this one-line decision has a direct unit
 * test instead of only being covered through a live connection.
 */
export function classifyCallResult(result: CallToolResult): number {
  return result.isError === true ? MCP_CALL_EXIT.toolError : MCP_CALL_EXIT.ok;
}

/**
 * Flatten a `CallToolResult` into stdout-shaped text: every text content
 * block joined by newlines. Non-text blocks (image/resource/audio) cannot be
 * rendered as plain text, so each becomes one descriptive line rather than
 * being silently dropped — the caller is told that data of that kind exists
 * even in the plain-text default output; `--json` carries it in full.
 */
export function renderResultAsText(result: CallToolResult): string {
  const lines: string[] = [];
  for (const block of result.content) {
    if (block.type === 'text') {
      lines.push(block.text);
    } else {
      lines.push(`[${block.type} content omitted — use --json to see it in full]`);
    }
  }
  return lines.join('\n');
}
