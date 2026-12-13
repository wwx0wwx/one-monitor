import { expect, test } from "vitest"
import { mean, percentage, withGaps } from "./history.ts"

test("uses successful raw samples only, no rounding a failure away", () => {
  expect(mean({ planned: 15, measured: 13, failed: 1, skipped: 2, sum_ms: 480 })).toBe(40)
  expect(mean({ planned: 1, measured: 0, failed: 0, skipped: 1, sum_ms: 0 })).toBeNull()
  expect(percentage(100 / 20000)).toBe("<0.1%")
  expect(percentage(99.99)).toBe(">99.9%")
})

test("missing buckets introduce a break, consecutive downsampled buckets do not", () => {
  const rows = withGaps([{ ts: 120, cpu: 10 }, { ts: 240, cpu: 12 }, { ts: 720, cpu: 1 }], 120)
  expect(rows).toHaveLength(4)
  expect(rows[2]).toEqual({ ts: 360000 })
})
