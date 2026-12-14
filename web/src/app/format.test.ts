import { describe, expect, it } from 'vitest';
import { formatMs } from './format';

describe('formatMs', () => {
  it('rounds a float average to whole milliseconds', () => {
    expect(formatMs(4083.966346153846)).toBe('4084ms');
  });

  it('keeps an integer unchanged', () => {
    expect(formatMs(3258)).toBe('3258ms');
  });

  it('shows a dash for a non-finite value', () => {
    expect(formatMs(Number.NaN)).toBe('—');
  });
});
