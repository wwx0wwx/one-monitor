import countryPoints from './countries.json'
import type { StatusServer } from './themes/stranding/types'

export type Reading = [time: number, up: number, down: number]

export class HttpError extends Error {
  constructor(readonly status: number) {
    super(`HTTP ${status}`)
  }
}

export const visitorPreview =
  typeof location !== 'undefined' && new URLSearchParams(location.search).get('visitor') === '1'

export async function readJSON(path: string, signal?: AbortSignal): Promise<unknown> {
  const controller = new AbortController()
  const onAbort = () => controller.abort(signal?.reason)
  if (signal) {
    if (signal.aborted) controller.abort(signal.reason)
    else signal.addEventListener('abort', onAbort, { once: true })
  }
  const timer = setTimeout(() => controller.abort(), 12000)
  try {
    const response = await fetch(path, {
      credentials: visitorPreview ? 'omit' : 'same-origin',
      cache: 'no-store',
      signal: controller.signal,
    })
    if (!response.ok) throw new HttpError(response.status)
    return await response.json()
  } finally {
    clearTimeout(timer)
    signal?.removeEventListener('abort', onAbort)
  }
}

const object = (value: unknown): Record<string, unknown> =>
  value && typeof value === 'object' && !Array.isArray(value) ? value as Record<string, unknown> : {}
const number = (v: unknown) => typeof v === 'number' && Number.isFinite(v) && v >= 0 ? v : undefined
const string = (v: unknown) => typeof v === 'string' ? v : ''
const ratio = (used: unknown, total: unknown) => {
  const u = number(used)
  const t = number(total)
  return u !== undefined && t ? u / t * 100 : undefined
}
const countries: Partial<Record<string, number[]>> = countryPoints

export function countryPosition(code: string): [number, number] | undefined {
  const key = code.trim().toUpperCase()
  const point = Object.hasOwn(countries, key) ? countries[key] : undefined
  return point ? [point[0], point[1]] : undefined
}

export function adaptSnapshot(data: unknown, now: number) {
  const body = object(data)
  if (!Array.isArray(body.nodes)) throw new Error('Invalid Monitor snapshot')
  const isAdmin = body.admin === true && !visitorPreview
  const servers: StatusServer[] = []
  const seen = new Set<number>()
  let today = 0
  let reported = false
  for (const raw of body.nodes) {
    const n = object(raw)
    const id = number(n.id)
    if (id === undefined || !Number.isSafeInteger(id) || seen.has(id) || (!isAdmin && n.public === false) || typeof n.online !== 'boolean') continue
    seen.add(id)
    const cc = string(n.country).toUpperCase()
    const m = object(n.metrics)
    const sinceAgo = number(n.last_seen_ago)
    const monthUp = number(n.month_tx)
    const monthDown = number(n.month_rx)
    const todayUp = number(n.day_tx)
    const todayDown = number(n.day_rx)
    if (todayUp !== undefined && todayDown !== undefined) {
      today += todayUp + todayDown
      reported = true
    }
    const limit = number(n.traffic_limit)
    const base = n.traffic_base === 1000 ? 1000 : 1024
    const cycle = monthUp !== undefined && monthDown !== undefined ? { up: monthUp, down: monthDown, base } : undefined
    const used = number(n.month_used) ?? (cycle && (n.traffic_mode === 'up' ? cycle.up
      : n.traffic_mode === 'down' ? cycle.down : n.traffic_mode === 'max' ? Math.max(cycle.up, cycle.down) : cycle.up + cycle.down))
    const load = Array.isArray(m.load) && m.load.length === 3 && m.load.every(v => number(v) !== undefined)
      ? m.load as number[] : undefined
    const expires = string(n.expires_at)
    // one-monitor's billing_hidden keeps a node's price off the public page, and
    // price === 0 is the hub's default for unpriced nodes.
    const priced = n.billing_hidden !== true
    const rawPrice = priced ? number(n.price) : undefined
    const price = rawPrice !== undefined && rawPrice > 0 ? rawPrice : undefined
    const currency = price !== undefined ? string(n.currency).toUpperCase() : ''
    const billing = price !== undefined ? string(n.billing_cycle) : ''
    servers.push({
      id,
      name: string(n.name).trim() || `#${id}`,
      cc: /^[A-Z]{2}$/.test(cc) ? cc : '',
      city: '',
      group: string(n.group).trim() || undefined,
      loc: countryPosition(cc),
      online: n.online,
      since: sinceAgo === undefined ? n.last_seen_ago === null ? 0 : number(n.last_seen) ?? 0 : now - sinceAgo,
      speed: n.online && n.metrics ? { up: number(m.net_tx), down: number(m.net_rx) } : undefined,
      sys: n.online && n.metrics ? {
        cpu: number(m.cpu), mem: ratio(m.mem_used, m.mem_total), disk: ratio(m.disk_used, m.disk_total),
        uptime: number(m.uptime), cores: number(n.cpu_cores), load,
      } : undefined,
      bandwidth: limit && used !== undefined ? { used, limit, base } : undefined,
      cycle,
      expires: /^\d{4}-\d{2}-\d{2}$/.test(expires) ? expires : undefined,
      os: string(n.os),
      price,
      currency: currency || undefined,
      billing: billing || undefined,
    })
  }
  return { servers, totals: { servers: servers.length, online: servers.filter(n => n.online).length, today: reported ? today : undefined } }
}

export async function nodeHistory(id: number, signal: AbortSignal): Promise<Reading[]> {
  const body = object(await readJSON(`/api/nodes/${id}/metrics?hours=1&series=metrics`, signal))
  if (!Array.isArray(body.metrics)) throw new Error('Invalid Monitor history')
  const readings = new Map<number, Reading>()
  for (const row of body.metrics) {
    const m = object(row)
    const ts = number(m.ts)
    const up = number(m.net_tx)
    const down = number(m.net_rx)
    if (ts && up !== undefined && down !== undefined) readings.set(ts, [ts, up, down])
  }
  return [...readings.values()].sort((a, b) => a[0] - b[0])
}

export interface ProbeLatency {
  name: string
  ms: number
}

// The latest latency of each probe this node takes part in, in median milliseconds.
// A bucket whose median timed out answers null; such probes are left out, and a
// hub without probe tasks answers an empty list.
export async function nodeLatency(id: number, signal?: AbortSignal): Promise<ProbeLatency[]> {
  const body = object(await readJSON(`/api/nodes/${id}/metrics?hours=1&series=ping`, signal))
  if (!Array.isArray(body.ping)) throw new Error('Invalid Monitor ping history')
  const names = object(body.probes)
  // The rows arrive in time order, so the last row per task is its freshest bucket.
  const latest = new Map<number, number | null>()
  for (const raw of body.ping) {
    const row = object(raw)
    const task = number(row.task_id)
    if (task === undefined) continue
    latest.set(task, number(row.latency) ?? null)
  }
  const out: ProbeLatency[] = []
  for (const [task, ms] of latest) {
    if (ms === null || ms < 0) continue
    out.push({ name: string(names[String(task)]) || `#${task}`, ms })
  }
  return out.sort((a, b) => a.ms - b.ms)
}
