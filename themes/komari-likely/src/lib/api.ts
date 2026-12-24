import { useEffect, useState } from "react"

export type Metrics = {
  uptime: number
  cpu: number
  load: [number, number, number]
  mem_total: number
  mem_used: number
  swap_total: number
  swap_used: number
  disk_total: number
  disk_used: number
  net_rx: number
  net_tx: number
  total_rx: number
  total_tx: number
  month_rx: number
  month_tx: number
  tcp: number
  udp: number
  procs: number
}

export const preview = typeof location !== "undefined" && new URLSearchParams(location.search).get("visitor") === "1"

export type Node = {
  billing_hidden?: boolean
  id: number
  name: string
  sort: number
  public: boolean
  online: boolean
  /** True when the agent's reported interface address is private/NAT. */
  nat?: boolean
  /** ISO 3166-1 alpha-2, or empty when the hub could not locate the address. */
  country: string
  /** Semicolon-separated badges the operator files the server under. */
  tag: string
  /** Filter dimension; empty means no group. */
  group: string
  last_seen: number
  last_seen_ago?: number | null
  metrics: Metrics | null
  os: string
  kernel: string
  arch: string
  virt: string
  cpu_name: string
  cpu_cores: number
  mem_total: number
  swap_total: number
  disk_total: number
  agent_version: string
  price: number
  currency: string
  billing_cycle: string
  expires_at: string | null
  traffic_limit: number
  traffic_mode: string
  traffic_reset_day: number
  total_rx: number
  total_tx: number
  month_rx: number
  month_tx: number
  month_used?: number
  month_start: string
  day_rx: number
  day_tx: number
  /** Panel only. */
  hostname?: string
  ip?: string
  remark?: string
}

export class ApiError extends Error {
  status: number
  constructor(status: number, message: string) {
    super(message)
    this.status = status
  }
}

/**
 * 15s: the hub's endpoints answer in milliseconds, so a request still pending
 * at this mark has been dropped by the network or a proxy on the way. Without
 * a timeout of its own, fetch waits on the browser's TCP limits -- minutes on
 * some stacks -- and the page sits on 「加载中…」 the whole way through. The
 * timer is cleared however the fetch leaves, so a normal response is never
 * aborted, and only this helper's own abort is translated: the engine's
 * AbortError wording would otherwise surface verbatim in the red line the
 * page shows.
 */
const TIMEOUT = 15_000

/** What a request that could not reach the hub is reported as. */
const UNREACHABLE = "连不上服务器：网络断了，或服务器没有响应"

async function fetchWithTimeout(path: string, init?: RequestInit): Promise<Response> {
  const boot = (globalThis as { __boot?: Record<string, Promise<Response>> }).__boot
  const canPrefetch =
    boot !== undefined &&
    (!init?.method || init.method === "GET") &&
    !init?.body &&
    !init?.headers &&
    Object.hasOwn(boot, path)
  const pending = canPrefetch ? boot[path] : undefined
  if (canPrefetch) delete boot[path]
  const control = new AbortController()
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    if (pending) {
      return await new Promise<Response>((resolve, reject) => {
        timer = setTimeout(() => reject(new ApiError(0, "请求超时")), TIMEOUT)
        pending.then(resolve, reject)
      })
    }
    timer = setTimeout(() => control.abort(), TIMEOUT)
    return await fetch(path, { ...init, credentials: preview ? "omit" : "same-origin", signal: control.signal })
  } catch (e) {
    if (e instanceof ApiError) throw e
    if (control.signal.aborted) throw new ApiError(0, "请求超时")
    // Nothing answered at all -- no connection, or the one there was dropped.
    // fetch reports that as a TypeError carrying the browser's own message, in
    // English and a different one per browser. Said once here, in the page's
    // language.
    if (e instanceof TypeError) throw new ApiError(0, UNREACHABLE)
    throw e
  } finally {
    clearTimeout(timer)
  }
}

function readRevision(res: Response): string | null {
  const rev = res.headers.get("x-theme-config-revision")?.trim()
  if (rev) return rev
  const etag = res.headers.get("etag")?.trim()
  if (!etag) return null
  return etag.replace(/^W\//, "").trim().replace(/^"|"$/g, "") || null
}

export async function api<T>(path: string, init?: RequestInit): Promise<T> {
  const res = await fetchWithTimeout(`/api${path}`, {
    ...init,
    headers: init?.body ? { "content-type": "application/json", ...init?.headers } : init?.headers,
  })
  // `|| \`HTTP ${status}\`` as the last resort: HTTP/2 dropped statusText, so a
  // bodiless failure from a proxy arrives as "" -- and an empty message reads
  // as no error to every caller that checks for one.
  if (!res.ok) throw new ApiError(res.status, (await res.text()) || res.statusText || `HTTP ${res.status}`)
  return res.status === 204 ? (undefined as T) : res.json()
}

export async function apiWithRev<T>(path: string, init?: RequestInit): Promise<{ data: T; rev: string | null }> {
  const res = await fetchWithTimeout(`/api${path}`, {
    ...init,
    headers: init?.body ? { "content-type": "application/json", ...init?.headers } : init?.headers,
  })
  if (!res.ok) throw new ApiError(res.status, (await res.text()) || res.statusText || `HTTP ${res.status}`)
  const data = res.status === 204 ? (undefined as T) : await res.json()
  return { data, rev: readRevision(res) }
}

/**
 * Per-node throughput history, one snapshot per push. Held beside the stream
 * that feeds it rather than in the summary tile so navigating to a node page
 * and back keeps the sparkline warm, and filtering by group/region sums only
 * the visible subset rather than the entire fleet.
 */
const KEEP = 60
const speedSamples: Map<number, { rx: number; tx: number }>[] = []

export function recordSpeedSample(nodes: Pick<Node, "id" | "online" | "metrics">[]) {
  const frame = new Map<number, { rx: number; tx: number }>()
  for (const n of nodes) {
    if (n.online && n.metrics) frame.set(n.id, { rx: n.metrics.net_rx, tx: n.metrics.net_tx })
  }
  speedSamples.push(frame)
  if (speedSamples.length > KEEP) speedSamples.shift()
}

export function clearSpeedSamples() {
  speedSamples.length = 0
}

/** Aggregated throughput series for a (possibly filtered) node slice. */
export function speedSeriesFor(nodes: Pick<Node, "id" | "online" | "metrics">[]): { rx: number; tx: number }[] {
  const ids = new Set(nodes.map((n) => n.id))
  if (speedSamples.length === 0) {
    const live = nodes.filter((n) => n.online && n.metrics)
    return [{
      rx: live.reduce((s, n) => s + n.metrics!.net_rx, 0),
      tx: live.reduce((s, n) => s + n.metrics!.net_tx, 0),
    }]
  }
  return speedSamples.map((frame) => {
    let rx = 0
    let tx = 0
    for (const id of ids) {
      const point = frame.get(id)
      if (point) {
        rx += point.rx
        tx += point.tx
      }
    }
    return { rx, tx }
  })
}

/** A malformed report must not remove every other node from the page. */
export function safeNodes(nodes: Node[]): Node[] {
  const number = (v: unknown) => typeof v === "number" && Number.isFinite(v) && v >= 0
  const fields = ["uptime", "cpu", "mem_total", "mem_used", "swap_total", "swap_used", "disk_total", "disk_used",
    "net_rx", "net_tx", "total_rx", "total_tx", "month_rx", "month_tx", "tcp", "udp", "procs"] as const
  return nodes.map((node) => {
    const m = node.metrics
    return !m || (fields.every((key) => number(m[key])) && Array.isArray(m.load) && m.load.length === 3 && m.load.every(number))
      ? node : { ...node, metrics: null }
  })
}

function monthUsedFor(mode: string, rx: number, tx: number): number {
  if (mode === "up") return tx
  if (mode === "down") return rx
  if (mode === "max") return Math.max(rx, tx)
  return rx + tx
}

/**
 * Stateful decoder for `/api/ws?v=2&gzip` (compact delta frames) with seamless
 * fallback to v1 full JSON frames from older hubs.
 */
export function createStreamDecoder() {
  let state: { nodes: Node[]; admin: boolean; rev: number; seq: number; ts: number } | null = null

  return {
    reset() {
      state = null
    },
    apply(raw: unknown): { nodes: Node[]; admin: boolean } | "resync" | null {
      if (!raw || typeof raw !== "object") return null
      const frame = raw as Record<string, unknown>
      if (!("type" in frame)) {
        if (!Array.isArray(frame.nodes)) return null
        state = null
        return { nodes: frame.nodes as Node[], admin: Boolean(frame.admin) }
      }
      if (frame.type === "full") {
        if (!Array.isArray(frame.nodes)) return null
        const nodes = frame.nodes as Node[]
        const admin = Boolean(frame.admin)
        state = {
          nodes,
          admin,
          rev: Number(frame.rev) || 0,
          seq: Number(frame.seq) || 0,
          ts: Number(frame.ts) || 0,
        }
        return { nodes, admin }
      }
      if (frame.type === "delta") {
        if (!Array.isArray(frame.u)) return "resync"
        const rev = Number(frame.rev) || 0
        const base = Number(frame.base) || 0
        const seq = Number(frame.seq) || 0
        const ts = Number(frame.ts) || 0
        if (!state || state.rev !== rev || state.seq !== base) return "resync"
        const dt = Math.max(0, ts - state.ts)
        const updates = new Map<number, unknown[]>()
        for (const item of frame.u) {
          if (Array.isArray(item) && item.length >= 5) {
            updates.set(Number(item[0]), item)
          }
        }
        const nextNodes = state.nodes.map((node) => {
          const row = updates.get(node.id)
          if (!row) {
            if (node.online && node.metrics && dt > 0) {
              return {
                ...node,
                last_seen_ago: node.last_seen > 0 ? Math.max(0, ts - node.last_seen) : null,
                metrics: { ...node.metrics, uptime: node.metrics.uptime + dt },
              }
            }
            if (!node.online && node.last_seen > 0) {
              return { ...node, last_seen_ago: Math.max(0, ts - node.last_seen) }
            }
            return node
          }
          const online = row[1] === 1
          const last_seen = Number(row[2]) || 0
          const d_rx = Number(row[3]) || 0
          const d_tx = Number(row[4]) || 0
          const total_rx = node.total_rx + d_rx
          const total_tx = node.total_tx + d_tx
          const month_rx = node.month_rx + d_rx
          const month_tx = node.month_tx + d_tx
          const day_rx = node.day_rx + d_rx
          const day_tx = node.day_tx + d_tx
          const month_used = monthUsedFor(node.traffic_mode, month_rx, month_tx)
          const last_seen_ago = last_seen > 0 ? Math.max(0, ts - last_seen) : null
          if (online && row.length >= 18) {
            const metrics: Metrics = {
              cpu: Number(row[5]) / 10,
              mem_total: node.mem_total,
              mem_used: Number(row[6]),
              swap_total: node.swap_total,
              swap_used: row[7] === null ? (node.metrics?.swap_used ?? 0) : Number(row[7]),
              disk_total: node.disk_total,
              disk_used: row[8] === null ? (node.metrics?.disk_used ?? 0) : Number(row[8]),
              net_rx: Number(row[9]),
              net_tx: Number(row[10]),
              uptime: Number(row[11]),
              load: [Number(row[12]) / 100, Number(row[13]) / 100, Number(row[14]) / 100],
              tcp: Number(row[15]),
              udp: Number(row[16]),
              procs: Number(row[17]),
              total_rx,
              total_tx,
              month_rx,
              month_tx,
            }
            return { ...node, online, last_seen, last_seen_ago, total_rx, total_tx, month_rx, month_tx, month_used, day_rx, day_tx, metrics }
          }
          return {
            ...node,
            online,
            last_seen,
            last_seen_ago,
            total_rx,
            total_tx,
            month_rx,
            month_tx,
            month_used,
            day_rx,
            day_tx,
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

async function decodeWsData(data: unknown): Promise<unknown> {
  if (typeof data === "string") return JSON.parse(data)
  if (data instanceof Blob && typeof DecompressionStream === "function") {
    const text = await new Response(data.stream().pipeThrough(new DecompressionStream("gzip"))).text()
    return JSON.parse(text)
  }
  return null
}

/**
 * Live node list. Uses `/api/ws?v=2&gzip` (delta + gzip) with transparent v1
 * fallback on older hubs, pauses streaming while the tab is hidden, and falls
 * back to polling if WebSockets cannot be established.
 */
export function useNodes() {
  const [nodes, setNodes] = useState<Node[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  // Set when the hub answers 401: the status page has been closed to anonymous
  // callers since this tab loaded. The hub also ends the stream, so this surfaces
  // on the fallback fetch the reconnect starts; a close allows a client to
  // re-query its state but cannot compel it.
  const [identity, setIdentity] = useState<boolean | null>(null)
  const [closed, setClosed] = useState(false)

  useEffect(() => {
    let socket: WebSocket | null = null
    let poll: ReturnType<typeof setInterval> | null = null
    let retry: ReturnType<typeof setTimeout> | null = null
    let stopped = false
    let paused = false
    const decoder = createStreamDecoder()

    const clearTimers = () => {
      if (poll) {
        clearInterval(poll)
        poll = null
      }
      if (retry) {
        clearTimeout(retry)
        retry = null
      }
    }

    const closeSocket = () => {
      const current = socket
      socket = null
      decoder.reset()
      current?.close()
    }

    const stop = () => {
      stopped = true
      document.removeEventListener("visibilitychange", onVisibility)
      closeSocket()
      clearTimers()
    }

    const receive = (list: Node[], admin: boolean) => {
      if (stopped) return
      setIdentity(admin)
      const safe = safeNodes(list)
      recordSpeedSample(safe)
      setNodes(safe)
      setError(null)
      setClosed(false)
    }

    const fetchOnce = () =>
      api<{ nodes: Node[]; admin: boolean }>("/nodes")
        .then((d) => receive(d.nodes, d.admin))
        .catch((e: Error) => {
          if (stopped) return
          setError(e.message)
          if (e instanceof ApiError && e.status === 401) {
            stop()
            clearSpeedSamples()
            setNodes(null)
            setIdentity(false)
            setClosed(true)
          }
        })

    const hasGzip = typeof DecompressionStream === "function"
    const url = `${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/api/ws?v=2${hasGzip ? "&gzip" : ""}`
    // A hub restart closes every stream. Without reconnecting, a page that
    // outlives a deploy would remain on the fallback poll for the rest of its
    // life, refreshing at a fifth of the live rate with no indication.
    const connect = () => {
      if (stopped || paused || preview) return
      closeSocket()
      let current: WebSocket
      try {
        current = new WebSocket(url)
      } catch {
        poll ??= setInterval(fetchOnce, 5000)
        return
      }
      socket = current
      let queue = Promise.resolve()
      current.onmessage = (event) => {
        queue = queue
          .then(async () => {
            if (stopped || paused || socket !== current) return
            const parsed = await decodeWsData(event.data)
            if (stopped || paused || socket !== current) return
            const applied = decoder.apply(parsed)
            if (applied === "resync") {
              closeSocket()
              connect()
              return
            }
            if (!applied) return
            receive(applied.nodes, applied.admin)
            // The stream has returned; the poll was only covering for it.
            if (poll) {
              clearInterval(poll)
              poll = null
            }
          })
          .catch(() => {
            if (!stopped && !paused && socket === current) current.close()
          })
      }
      current.onerror = () => current.close()
      current.onclose = () => {
        if (stopped || paused || socket !== current) return
        socket = null
        decoder.reset()
        poll ??= setInterval(fetchOnce, 5000)
        retry = setTimeout(connect, 5000)
      }
    }

    const onVisibility = () => {
      if (stopped) return
      if (document.hidden) {
        paused = true
        closeSocket()
        clearTimers()
      } else if (paused) {
        paused = false
        void fetchOnce()
        if (preview) poll ??= setInterval(fetchOnce, 5000)
        else connect()
      }
    }

    document.addEventListener("visibilitychange", onVisibility)
    void fetchOnce()
    if (document.hidden) {
      paused = true
    } else if (preview) {
      poll = setInterval(fetchOnce, 5000)
    } else {
      connect()
    }

    return stop
  }, [])

  return { nodes, error, closed, identity }
}
