/**
 * Averages arrive from the API as floats (for example 4083.966346153846).
 * Durations are shown as whole milliseconds so a computed average can never
 * stretch a stat card past its column.
 */
export function formatMs(value: number): string {
  if (!Number.isFinite(value)) return '—';
  return `${Math.round(value)}ms`;
}
