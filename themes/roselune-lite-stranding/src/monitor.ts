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
  const boot = (globalThis as { __boot?: Record<string, Promise<Response>> }).__boot
  const hasPrefetch = boot !== undefined && Object.hasOwn(boot, path)
  const pending = hasPrefetch ? boot[path] : undefined
  if (hasPrefetch) delete boot[path]
  const controller = new AbortController()
  const onAbort = () => controller.abort(signal?.reason)
  if (signal) {
    if (signal.aborted) controller.abort(signal.reason)
    else signal.addEventListener('abort', onAbort, { once: true })
  }
  const timer = setTimeout(() => controller.abort(), 12000)
  try {
    let response: Response
    if (pending) {
      response = await new Promise<Response>((resolve, reject) => {
        if (controller.signal.aborted) {
          reject(controller.signal.reason ?? new DOMException('Aborted', 'AbortError'))
          return
        }
        const onStop = () => reject(controller.signal.reason ?? new DOMException('Aborted', 'AbortError'))
        controller.signal.addEventListener('abort', onStop, { once: true })
        pending.then(
          (res) => {
            controller.signal.removeEventListener('abort', onStop)
            resolve(res)
          },
          (err) => {
            controller.signal.removeEventListener('abort', onStop)
            reject(err)
          },
        )
      })
    } else {
      response = await fetch(path, {
        credentials: visitorPreview ? 'omit' : 'same-origin',
        cache: 'no-store',
        signal: controller.signal,
      })
    }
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

function monthUsedFor(mode: unknown, rx: number, tx: number): number {
  if (mode === 'up') return tx
  if (mode === 'down') return rx
  if (mode === 'max') return Math.max(rx, tx)
  return rx + tx
}

/**
 * Reconstructs Monitor snapshot objects from `/api/ws?v=2&gzip` delta frames,
 * while transparently accepting legacy v1 full JSON frames from older hubs.
 */
export function createStreamDecoder() {
  let state: { nodes: Record<string, unknown>[]; admin: boolean; rev: number; seq: number; ts: number } | null = null

  return {
    reset() {
      state = null
    },
    apply(raw: unknown): { nodes: Record<string, unknown>[]; admin: boolean } | 'resync' | null {
      const frame = object(raw)
      if (!('type' in frame)) {
        if (!Array.isArray(frame.nodes)) return null
        state = null
        return { nodes: frame.nodes as Record<string, unknown>[], admin: frame.admin === true }
      }
      if (frame.type === 'full') {
        if (!Array.isArray(frame.nodes)) return null
        const nodes = frame.nodes.map(object)
        const admin = frame.admin === true
        state = {
          nodes,
          admin,
          rev: Number(frame.rev) || 0,
          seq: Number(frame.seq) || 0,
          ts: Number(frame.ts) || 0,
        }
        return { nodes, admin }
      }
      if (frame.type === 'delta') {
        if (!Array.isArray(frame.u)) return 'resync'
        const rev = Number(frame.rev) || 0
        const base = Number(frame.base) || 0
        const seq = Number(frame.seq) || 0
        const ts = Number(frame.ts) || 0
        if (!state || state.rev !== rev || state.seq !== base) return 'resync'
        const dt = Math.max(0, ts - state.ts)
        const updates = new Map<number, unknown[]>()
        for (const item of frame.u) {
          if (Array.isArray(item) && item.length >= 5) {
            updates.set(Number(item[0]), item)
          }
        }
        const nextNodes = state.nodes.map((node) => {
          const id = number(node.id)
          const row = id !== undefined ? updates.get(id) : undefined
          if (!row) {
            const lastSeen = number(node.last_seen) ?? 0
            if (node.online === true && node.metrics && typeof node.metrics === 'object' && dt > 0) {
              const prevM = object(node.metrics)
              const prevUp = number(prevM.uptime) ?? 0
              return {
                ...node,
                last_seen_ago: lastSeen > 0 ? Math.max(0, ts - lastSeen) : null,
                metrics: { ...prevM, uptime: prevUp + dt },
              }
            }
            if (node.online === false && lastSeen > 0) {
              return { ...node, last_seen_ago: Math.max(0, ts - lastSeen) }
            }
            return node
          }
          const online = row[1] === 1
          const lastSeen = Number(row[2]) || 0
          const dRx = Number(row[3]) || 0
          const dTx = Number(row[4]) || 0
          const totalRx = (number(node.total_rx) ?? 0) + dRx
          const totalTx = (number(node.total_tx) ?? 0) + dTx
          const monthRx = (number(node.month_rx) ?? 0) + dRx
          const monthTx = (number(node.month_tx) ?? 0) + dTx
          const dayRx = (number(node.day_rx) ?? 0) + dRx
          const dayTx = (number(node.day_tx) ?? 0) + dTx
          const monthUsed = monthUsedFor(node.traffic_mode, monthRx, monthTx)
          const lastSeenAgo = lastSeen > 0 ? Math.max(0, ts - lastSeen) : null
          if (online && row.length >= 18) {
            const prevM = object(node.metrics)
            const metrics = {
              cpu: Number(row[5]) / 10,
              mem_total: number(node.mem_total) ?? 0,
              mem_used: Number(row[6]),
              swap_total: number(node.swap_total) ?? 0,
              swap_used: row[7] === null ? (number(prevM.swap_used) ?? 0) : Number(row[7]),
              disk_total: number(node.disk_total) ?? 0,
              disk_used: row[8] === null ? (number(prevM.disk_used) ?? 0) : Number(row[8]),
              net_rx: Number(row[9]),
              net_tx: Number(row[10]),
              uptime: Number(row[11]),
              load: [Number(row[12]) / 100, Number(row[13]) / 100, Number(row[14]) / 100],
              tcp: Number(row[15]),
              udp: Number(row[16]),
              procs: Number(row[17]),
              total_rx: totalRx,
              total_tx: totalTx,
              month_rx: monthRx,
              month_tx: monthTx,
            }
            return {
              ...node,
              online,
              last_seen: lastSeen,
              last_seen_ago: lastSeenAgo,
              total_rx: totalRx,
              total_tx: totalTx,
              month_rx: monthRx,
              month_tx: monthTx,
              month_used: monthUsed,
              day_rx: dayRx,
              day_tx: dayTx,
              metrics,
            }
          }
          return {
            ...node,
            online,
            last_seen: lastSeen,
            last_seen_ago: lastSeenAgo,
            total_rx: totalRx,
            total_tx: totalTx,
            month_rx: monthRx,
            month_tx: monthTx,
            month_used: monthUsed,
            day_rx: dayRx,
            day_tx: dayTx,
            metrics: online ? node.metrics : null,
          }
        })
        state = { ...state, nodes: nextNodes, seq, ts }
        return { nodes: nextNodes, admin: state.admin }
      }
      return null
    },
  }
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
