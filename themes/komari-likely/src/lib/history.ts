export type Totals = { planned: number; measured: number; failed: number; skipped: number; sum_ms: number }

export function mean(stats?: Totals) {
  return stats && stats.measured > stats.failed ? stats.sum_ms / (stats.measured - stats.failed) : null
}

export function percentage(value: number) {
  if (value > 0 && value < 0.1) return "<0.1%"
  if (value > 99.9 && value < 100) return ">99.9%"
  return value.toFixed(1) + "%"
}

// One empty row is enough to break all series, even for a very long outage.
export function withGaps<T extends { ts: number }>(samples: T[], step?: number) {
  const rows: (T | { ts: number })[] = []
  for (let i = 0; i < samples.length; i++) {
    const previous = samples[i - 1]
    if (previous && step && samples[i].ts - previous.ts > step) {
      rows.push({ ts: (previous.ts + step) * 1000 })
    }
    rows.push({ ...samples[i], ts: samples[i].ts * 1000 })
  }
  return rows
}
