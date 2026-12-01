import { describe, expect, it } from 'vitest';
import { classifyCallResult, MCP_CALL_EXIT, renderResultAsText } from '../../src/cli/mcp-call.js';
import type { CallToolResult } from '../../src/cli/mcp-call.js';

function result(partial: Partial<CallToolResult>): CallToolResult {
  return { content: [], ...partial } as CallToolResult;
}

describe('classifyCallResult', () => {
  it('maps a successful result (isError absent) to the ok exit code', () => {
    expect(classifyCallResult(result({}))).toBe(MCP_CALL_EXIT.ok);
  });

  it('maps isError: false to the ok exit code', () => {
    expect(classifyCallResult(result({ isError: false }))).toBe(MCP_CALL_EXIT.ok);
  });

  it('maps isError: true to the tool-error exit code', () => {
    expect(classifyCallResult(result({ isError: true }))).toBe(MCP_CALL_EXIT.toolError);
  });
});

describe('renderResultAsText', () => {
  it('joins multiple text content blocks with newlines', () => {
    const rendered = renderResultAsText(
      result({
        content: [
          { type: 'text', text: 'first line' },
          { type: 'text', text: 'second line' },
        ],
      }),
    );
    expect(rendered).toBe('first line\nsecond line');
  });

  it('describes non-text content instead of dropping it silently', () => {
    const rendered = renderResultAsText(
      result({
        content: [
          { type: 'text', text: 'before' },
          { type: 'image', data: 'YQ==', mimeType: 'image/png' },
        ],
      }),
    );
    expect(rendered).toContain('before');
    expect(rendered).toContain('[image content omitted — use --json to see it in full]');
  });

  it('returns an empty string for a result with no content blocks', () => {
    expect(renderResultAsText(result({ content: [] }))).toBe('');
  });
});
