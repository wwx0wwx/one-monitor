import { expect, test } from "vitest"
import { createElement } from "react"
import { renderToStaticMarkup } from "react-dom/server"
import { cnyPer, summarizeCost, useCnyRate } from "./fx.ts"

const table = { fetchedAt: Date.now(), date: "2026-01-01", usd: { cny: 7.0, eur: 0.9, usd: 1.0 } }

function dateOffset(days: number): string {
  const d = new Date()
  d.setDate(d.getDate() + days)
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`
}

test("cnyPer converts listed currencies and rejects prototype keys", () => {
  expect(cnyPer("CNY", table)).toBe(1)
  expect(cnyPer("USD", table)).toBe(7)
  expect(cnyPer("UNKNOWN", table)).toBeNull()
  expect(cnyPer("constructor", table)).toBeNull()
  expect(cnyPer("toString", table)).toBeNull()
})

test("summarizeCost excludes already-expired and one-time nodes from daily burn", () => {
  const result = summarizeCost(
    [
      { price: 30, currency: "CNY", billing_cycle: "monthly", expires_at: dateOffset(-5) },
      { price: 100, currency: "EUR", billing_cycle: "once", expires_at: dateOffset(-2) },
    ],
    table,
  )
  expect(result.known).toBe(1)
  expect(result.daily).toBe(0)
  expect(result.value).toBe(0)
  expect(result.approx).toBe(false)

  const active = summarizeCost(
    [{ price: 30, currency: "CNY", billing_cycle: "monthly", expires_at: dateOffset(15) }],
    table,
  )
  expect(active.daily).toBeCloseTo(1, 5)
  expect(active.value).toBeCloseTo(15, 0)
})

test("hidden billing omits the currency even with a cached exchange table", () => {
  expect(cnyPer(undefined, table)).toBeNull()
  function Rate() {
    const { rate } = useCnyRate(undefined)
    return rate === null ? "hidden" : "unexpected"
  }
  expect(renderToStaticMarkup(createElement(Rate))).toBe("hidden")
})
