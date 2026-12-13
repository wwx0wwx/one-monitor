import { useContext, useEffect, useState } from "react"

import { DisplayContext } from "@/lib/display"
import { CYCLE_DAYS, daysUntil } from "@/lib/format"

/**
 * The day's published USD table -- never a hand-written approximation. Two
 * public sources, no key: a jsDelivr-hosted daily build (the same CDN the flags
 * come from, and the friendlier one for visitors behind the firewall) with
 * ExchangeRate-API's open endpoint behind it. Both publish daily and agree with
 * each other to the third decimal; either serves alone.
 */
const SOURCES = [
  // { date, usd: { cny: 6.71, ... } } -- lowercase codes, per 1 USD
  "https://cdn.jsdelivr.net/npm/@fawazahmed0/currency-api@latest/v1/currencies/usd.min.json",
  // { result: "success", rates: { CNY: 6.72, ... } } -- uppercase, per 1 USD
  "https://open.er-api.com/v6/latest/USD",
]

/** A day: the sources refresh daily, and a visitor's tab outliving that is no
 *  reason to keep quoting yesterday's table. */
const KEEP = 24 * 60 * 60 * 1000

type Table = { fetchedAt: number; date: string; usd: Record<string, number> }

function readCache(): Table | undefined {
  try {
    const raw = localStorage.getItem("fx")
    if (!raw) return undefined
    const saved = JSON.parse(raw) as Table
    // Shape check before use: the "fx" key is shared namespace, and whatever
    // parses is not necessarily the table this version wrote -- a table
    // without its usd rows, a fetchedAt that is a string. Comparing against a
    // non-number or reading a missing row would surface as NaN rates, so
    // anything not shaped like a table counts as no cache and reloads.
    const shaped = saved && typeof saved === "object"
      && saved.usd && typeof saved.usd === "object"
      && Number.isFinite(saved.usd.cny) && Number.isFinite(saved.fetchedAt)
    return shaped && Date.now() - saved.fetchedAt < KEEP ? saved : undefined
  } catch {
    return undefined
  }
}

// One load per tab however many detail pages open onto it.
let inflight: Promise<Table | null> | null = null

const FX_TIMEOUT_MS = 10_000

async function load(): Promise<Table | null> {
  const ask = inflight ??= (async () => {
    for (const url of SOURCES) {
      const control = new AbortController()
      const timer = setTimeout(() => control.abort(), FX_TIMEOUT_MS)
      try {
        const res = await fetch(url, { signal: control.signal })
        if (!res.ok) continue
        const json = await res.json()
        // The two sources name their table's day differently; both are the day
        // the numbers were published, which is what the tooltip owes the reader.
        const usd = url.includes("er-api")
          ? Object.fromEntries(Object.entries(json.rates ?? {}).map(([k, v]) => [k.toLowerCase(), Number(v)]))
          : json.usd
        const date = url.includes("er-api")
          ? (json.time_last_update_unix ? new Date(json.time_last_update_unix * 1000).toISOString().slice(0, 10) : "")
          : String(json.date ?? "")
        if (usd?.cny > 0) {
          const fresh = { fetchedAt: Date.now(), date, usd }
          try {
            localStorage.setItem("fx", JSON.stringify(fresh))
          } catch {
            // Private mode: this tab's memory serves the rest of it.
          }
          return fresh
        }
      } catch {
        // This source is unreachable or timed out; the next one gets to answer.
      } finally {
        clearTimeout(timer)
      }
    }
    return null
  })()
  try {
    return await ask
  } finally {
    inflight = null
  }
}

/**
 * The whole table as a hook, for callers with more than one currency to
 * convert. Same three states as [`useCnyRate`].
 */
export function useCnyTable(enabled = true): Table | null | undefined {
  const [table, setTable] = useState<Table | null | undefined>(readCache)
  // With the table switched off nothing is asked and nothing is quoted: null
  // throughout, the answer that stands for "no source answered".
  const { fx } = useContext(DisplayContext)
  useEffect(() => {
    if (!enabled || !fx || table !== undefined) return
    let active = true
    load().then((fresh) => {
      if (active) setTable(fresh)
    })
    return () => {
      active = false
    }
  }, [table, fx, enabled])
  return enabled && fx ? table : null
}

/** CNY per one unit of `code` from a loaded table; null when the table does
 *  not list the currency. */
export function cnyPer(code: string | undefined, table: NonNullable<Table>): number | null {
  if (code === "CNY") return 1
  if (!code) return null
  const key = code.toLowerCase()
  // Own-property check guards against prototype keys like "constructor" or "toString".
  if (!table.usd || !Object.hasOwn(table.usd, key)) return null
  const perUsd = table.usd[key]
  return typeof perUsd === "number" && Number.isFinite(perUsd) && perUsd > 0 && table.usd.cny > 0
    ? table.usd.cny / perUsd
    : null
}

/**
 * Units of CNY one unit of `code` buys, with the day the table was published.
 * `rate` is `undefined` while the table is still loading, `null` when no source
 * answered or the table does not list the currency, `1` for CNY itself without
 * touching the network.
 */
export function useCnyRate(code: string | undefined): { rate: number | null | undefined; date?: string } {
  const table = useCnyTable(!!code && code !== "CNY")
  if (!code) return { rate: null }
  if (code === "CNY") return { rate: 1 }
  if (!table) return { rate: table === undefined ? undefined : null }
  return { rate: cnyPer(code, table), date: table.date }
}

/**
 * Summarises the daily burn and remaining value (in CNY) for a set of priced
 * servers. One-time purchases have no recurring cycle; already-expired servers
 * contribute neither daily burn nor remaining value so the two figures never
 * contradict each other.
 */
export function summarizeCost(
  nodes: { price: number; currency: string; billing_cycle: string; expires_at: string | null }[],
  table: NonNullable<Table>,
): { daily: number; value: number; approx: boolean; known: number } {
  let daily = 0
  let value = 0
  let foreignUsed = false
  let known = 0
  for (const n of nodes) {
    const span = CYCLE_DAYS[n.billing_cycle]
    if (n.price <= 0 || !span) continue
    const fx = cnyPer(n.currency, table)
    if (fx === null) continue
    known++
    const days = daysUntil(n.expires_at)
    // Already-expired servers are no longer actively incurring recurring cost.
    if (days !== null && days < 0) continue
    if (n.currency !== "CNY") foreignUsed = true
    daily += (n.price * fx) / span
    if (days !== null) value += (n.price * fx * Math.max(0, days)) / span
  }
  return { daily, value, approx: foreignUsed && (daily > 0 || value > 0), known }
}
