/** Normalize Unix seconds for comparison while preserving the stored value. */
export function sidebarFlagTimeMillis(timestamp: number): number {
  return timestamp >= 1_000_000_000 && timestamp < 10_000_000_000
    ? timestamp * 1_000
    : timestamp;
}
