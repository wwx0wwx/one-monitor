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

export type Node = {
  id: number
  name: string
  sort: number
  public: boolean
  online: boolean
  /** True when the agent's reported interface address is private/NAT. */
  nat?: boolean
  last_seen: number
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
  month_start: string
  /** Panel only. */
  hostname?: string
  /** ISO 3166-1 alpha-2, derived from the address the agent connects from. */
  country: string
  ip?: string
  ipv4?: string
  ipv6?: string
  remark?: string
  /** Panel only. Whether going offline and returning are announced. */
  notify?: boolean
  /** Panel only. Whether an expiry date past due rolls forward whole billing
   *  cycles while the node keeps reporting. Off by default. */
  auto_renew?: boolean
  /** Semicolon-separated badges, shown on the public card. */
  tag: string
  /** Filter dimension for the panel and the public page; empty means none. */
  group: string
}

export type PingTask = { id: number; name: string; target: string; interval: number; nodes: number[] }

/** Form snapshots must never overwrite fields the user did not edit. */
export function changes<T extends object>(initial: T, values: Partial<T>): Partial<T> {
  return Object.fromEntries(Object.entries(values).filter(([key, value]) => value !== initial[key as keyof T])) as Partial<T>
}

/**
 * Runs `fn` across `items` with at most `limit` concurrent promises in flight,
 * preserving input order in the returned `PromiseSettledResult` list.
 */
export async function runPool<T, R>(
  items: readonly T[],
  limit: number,
  fn: (item: T, index: number) => Promise<R>,
): Promise<PromiseSettledResult<R>[]> {
  const results = new Array<PromiseSettledResult<R>>(items.length)
  if (!items.length) return results
  const width = Math.max(1, Math.min(Math.floor(limit), items.length))
  let next = 0
  async function worker() {
    while (next < items.length) {
      const index = next++
      try {
        results[index] = { status: "fulfilled", value: await fn(items[index], index) }
      } catch (reason) {
        results[index] = { status: "rejected", reason }
      }
    }
  }
  await Promise.all(Array.from({ length: width }, worker))
  return results
}

export const GIB = 1024 ** 3

/**
 * The traffic fields as a `TrafficPatch`: GB entered by hand, bytes on the wire,
 * and only the counters actually given a value.
 *
 * An emptied field means the counter is left unchanged rather than set to zero.
 * The patch is entirely `Option` and `set_traffic` COALESCEs, so omitting the key
 * expresses that; sending 0 would clear a lifetime total, the one figure that may
 * never decrease and that nothing can recompute. Zeroing deliberately remains one
 * keystroke away.
 */
export function trafficCorrection(
  pristine: Record<string, string>,
  typed: Record<string, string>,
): Record<string, number> {
  return Object.fromEntries(
    Object.entries(changes(pristine, typed))
      .filter(([, value]) => String(value).trim() !== "")
      .map(([key, value]) => [key, Math.round(Number(value) * GIB)]),
  )
}

/** Private, carrier-grade NAT, loopback or link-local IPv4: unreachable from outside the machine's own network. */
function isLocalV4(ip: string): boolean {
  const [a, b] = ip.split(".").map(Number)
  return a === 10 || a === 127 || (a === 172 && b >= 16 && b < 32) || (a === 192 && b === 168) ||
    (a === 100 && b >= 64 && b < 128) || (a === 169 && b === 254) || a === 0
}

/** ULA (fc00::/7), link-local (fe80::/10), loopback (::1) or unspecified (::) IPv6. */
function isLocalV6(ip: string): boolean {
  const lower = ip.trim().toLowerCase()
  if (lower === "::" || lower === "::1") return true
  const mapped = lower.startsWith("::ffff:") ? lower.slice(7) : ""
  if (mapped.includes(".")) return isLocalV4(mapped)
  const first = parseInt(lower.split(":")[0] || "0", 16)
  return Number.isFinite(first) && ((first & 0xfe00) === 0xfc00 || (first & 0xffc0) === 0xfe80)
}

function isLocalIp(ip: string): boolean {
  return ip.includes(":") ? isLocalV6(ip) : isLocalV4(ip)
}

/**
 * The addresses shown for a node. Behind NAT the interface holds only private
 * IPv4/ULA IPv6 while the connection arrives from a public address; prefer
 * globally reachable addresses and fall back to the hub-observed peer IP when
 * the reported interface for that family is private or absent.
 */
export function addresses(node: Pick<Node, "ip" | "ipv4" | "ipv6">): string[] {
  const reported = [node.ipv4, node.ipv6].filter(Boolean) as string[]
  const { ip } = node
  const publicReported = reported.filter((a) => !isLocalIp(a))
  if (ip && !isLocalIp(ip)) {
    const isV4 = ip.includes(".")
    const hasPublicSameFamily = publicReported.some((a) => a.includes(".") === isV4)
    const pub = hasPublicSameFamily ? publicReported : [ip, ...publicReported]
    return [...new Set(pub)]
  }
  return publicReported.length ? publicReported : reported.length ? reported : ip ? [ip] : []
}

/** Installation commands require a TLS origin with a domain, never an IP. */
export function provisioningSite(site: string): string {
  try {
    const u = new URL(site)
    return u.protocol === "https:" && !u.hostname.startsWith("[") && !/^\d+\.\d+\.\d+\.\d+$/.test(u.hostname)
      && u.hostname !== "localhost" && !u.hostname.endsWith(".localhost") && !u.username && !u.password
      && u.pathname === "/" && !u.search && !u.hash ? u.origin : ""
  } catch {
    return ""
  }
}

export class ApiError extends Error {
  status: number
  /**
   * A name the hub gives a refusal when a sentence is not enough for the panel
   * to act on, as with the restore route's 409. Absent for every other answer.
   */
  code?: string
  constructor(status: number, message: string, code?: string) {
    super(message)
    this.status = status
    this.code = code
  }
}

/** One request may not hang forever. */
const REQUEST_TIMEOUT_MS = 15_000

/**
 * The limit for the requests that move a whole file, in either direction.
 *
 * The database's own work: exporting a backup copies the file and hashes every
 * row in it; importing one verifies all of that before the first page is
 * copied; the data page counts the history; reclaiming space rebuilds the file.
 * All grow with the database, and past a few million history rows each took
 * longer than the ordinary limit on a small machine.
 *
 * And a file crossing the network: a GeoIP database runs to 128 MiB and the hub
 * gives its own download five minutes, a theme archive comes over a link that
 * may be slow or proxied, and a theme upload goes up in pieces of 4 MiB. On a
 * slow link each outgrew the ordinary limit.
 *
 * In every case the hub was well and the work was being done, and the panel
 * reported a timeout. Five minutes covers the largest file the hub restores
 * (256 MiB) on a small machine, and still puts an end to a hub that has stopped
 * answering.
 */
const DATABASE_TIMEOUT_MS = 5 * 60_000

/** Request paths (as `fetch` sees them) answered after a whole file has been read, fetched or taken in. */
const LONG_ROUTES = [
  "/api/db",
  "/api/db/backup",
  "/api/db/restore",
  "/api/db/vacuum",
  "/api/geoip/update",
  "/api/themes",
]

/** The theme updater's route, which names the theme it updates. */
const LONG_ROUTE_PATTERNS = [/^\/api\/themes\/[^/]+\/update$/]

/**
 * How long `path` may take to answer: the ordinary limit, or the long one for
 * the routes in `LONG_ROUTES` and the theme updater's. The query is not part of
 * the comparison -- a restore piece carries its offset there.
 */
/**
 * fetch could not reach the hub at all: no connection, or the one there was
 * dropped. Still a `TypeError`, which is what fetch rejects with and how the
 * upload's retries tell this fault from a refusal; what changes is only what
 * it says. Its own message is the browser's -- "Failed to fetch", "Load
 * failed", "NetworkError when attempting to fetch resource." -- in English,
 * and a different one per browser.
 */
export class NetworkError extends TypeError {}

/** What a request that could not reach the hub is reported as. */
const UNREACHABLE = "连不上服务器：请检查网络，或确认 hub 还在运行"

export function requestTimeoutMs(path: string): number {
  const route = path.split("?")[0]
  const long = LONG_ROUTES.includes(route) || LONG_ROUTE_PATTERNS.some((pattern) => pattern.test(route))
  return long ? DATABASE_TIMEOUT_MS : REQUEST_TIMEOUT_MS
}

/** The message `request` aborts with when that time is up. Read by name and message by the one caller that tells a timeout from a cancel. */
const TIMED_OUT = "请求超时"

/**
 * fetch with a hard timeout and a forwarded caller signal. The timeout aborts
 * with a reason rather than a bare `abort()`: fetch rejects with exactly that
 * value, so every existing branch on `name === "AbortError"` keeps working while
 * the message still says what happened. The caller's own signal is linked by
 * hand -- an already-aborted one never fires its event again -- and both the
 * timer and the listener are dropped in `finally` no matter how the request
 * ends, or one abandoned call would hold a timer each until it fired.
 */
async function request(path: string, init: RequestInit): Promise<Response> {
  const controller = new AbortController()
  const timeout = setTimeout(() => controller.abort(new DOMException(TIMED_OUT, "AbortError")), requestTimeoutMs(path))
  const caller = init.signal
  const forward = () => controller.abort(caller?.reason)
  if (caller) {
    if (caller.aborted) controller.abort(caller.reason)
    else caller.addEventListener("abort", forward)
  }
  try {
    return await fetch(path, { ...init, signal: controller.signal })
  } catch (e) {
    if (e instanceof TypeError) throw new NetworkError(UNREACHABLE)
    throw e
  } finally {
    clearTimeout(timeout)
    caller?.removeEventListener("abort", forward)
  }
}

/**
 * The request every panel call shares: the timeout above, one place for the
 * empty-message fallback, and the session-expiry exit. A 401 on anything but
 * the sign-in call itself means the session is gone -- revoked from another
 * device, a password change, a restore -- so the browser is sent back to
 * /admin, where /me answers `authed: false` and the sign-in page renders.
 * `/nodes` is exempt alongside `/auth/login`: with the public page switched
 * off it answers 401 to anyone not signed in, and the anonymous visitor
 * standing on the login page would otherwise be reloaded in a loop forever;
 * that call has its own expiry handling in useNodes.
 */
async function raw(path: string, init?: RequestInit): Promise<Response> {
  const res = await request(`/api${path}`, {
    ...init,
    headers: init?.body ? { "content-type": "application/json", ...init?.headers } : init?.headers,
  })
  if (!res.ok) {
    if (res.status === 401 && !path.startsWith("/auth/login") && path !== "/nodes") location.assign("/admin")
    // HTTP/2 and HTTP/3 dropped the reason phrase, and a bodiless answer from
    // a proxy in front of the hub reads as "" -- without the status line as
    // the last resort, the toast that catches this shows an empty string and
    // reads as no error at all.
    throw new ApiError(res.status, (await res.text()) || res.statusText || `HTTP ${res.status}`)
  }
  return res
}

function readRevision(res: Response): string | null {
  const rev = res.headers.get("x-theme-config-revision")?.trim()
  if (rev) return rev
  const etag = res.headers.get("etag")?.trim()
  if (!etag) return null
  return etag.replace(/^W\//, "").trim().replace(/^"|"$/g, "") || null
}

export async function api<T>(path: string, init?: RequestInit): Promise<T> {
  const res = await raw(path, init)
  return res.status === 204 ? (undefined as T) : res.json()
}

export async function apiWithRev<T>(path: string, init?: RequestInit): Promise<{ data: T; rev: string | null }> {
  const res = await raw(path, init)
  const data = res.status === 204 ? (undefined as T) : await res.json()
  return { data, rev: readRevision(res) }
}

/** Confirm binary/bodyless operations via UTF-8 JSON. Only the opaque,
 * session-bound approval is used on the file request. */
export async function confirmation(scope: "backup" | "theme" | "disable-totp", current_password: string) {
  const { ticket } = await api<{ticket:string}>("/auth/confirm", {
    method: "POST", body: JSON.stringify({scope, current_password}),
  })
  return { "X-Confirmation": ticket }
}

/** For the responses that are not JSON: same timeout, same 401 exit, a Response to read a blob from. */
export async function download(path: string, headers?: Record<string, string>): Promise<Response> {
  return raw(path, headers ? { headers } : undefined)
}

/**
 * 4 MiB: the only size a reverse proxy must pass, whatever the file behind it
 * weighs. The hub accepts up to 8 MiB per request, so this can change without
 * touching the server or negotiating first.
 */
const CHUNK = 4 * 1024 * 1024

/**
 * Where one piece of an upload is sent. `path` may already carry a query of
 * its own, as the restore route's answer to a failed checksum does.
 */
export function uploadPath(path: string, offset: number, size: number): string {
  return `/api${path}${path.includes("?") ? "&" : "?"}offset=${offset}&total=${size}`
}

/**
 * What a refusal said, for the error thrown on it. The hub answers 4xx in plain
 * text -- or, where the panel has to act on more than a sentence, as JSON
 * naming the refusal; the restore route's 409 is the one so far.
 */
function refusal(status: number, body: string): ApiError {
  if (status === 413) {
    // Never reached the hub: the proxy in front answered, and only its own
    // logs record it. The message names the setting responsible.
    return new ApiError(status, "反向代理拒收了 4 MiB 的分片，把 nginx 的 client_max_body_size 调到 8m")
  }
  try {
    const named = JSON.parse(body) as { error?: unknown; message?: unknown }
    if (typeof named.error === "string" && typeof named.message === "string") {
      return new ApiError(status, named.message, named.error)
    }
  } catch {
    // Plain text, as nearly every refusal is.
  }
  return new ApiError(status, body || `HTTP ${status}`)
}

/**
 * Each file has a new upload id. A retry keeps its offset and id.
 * Web Crypto hashes each part without loading an entire backup into RAM.
 *
 * A failed chunk is resent at the same offset, up to two more times with a
 * 500 ms then 1500 ms backoff. The hub's `receive()` makes that safe by design:
 * it accepts a piece only when it begins exactly where the file on disk already
 * ends, and a failure truncates back to that boundary -- a piece lands whole or
 * not at all -- so a resend after a failure that wrote nothing aligns, and two
 * failures in a row leave nothing half-written behind. The one piece that
 * cannot be resent is one the hub did take whose answer was lost: the resend
 * finds the file longer than its offset, the hub refuses it with 400, and the
 * upload ends with that message. Network errors, HTTP 5xx and 429 are transient
 * and worth another attempt; any other 4xx is a verdict on the request itself
 * (the proxy's 413, the hub's own 400) and is thrown without retrying.
 */
export async function upload<T>(
  path: string,
  file: File,
  onProgress?: (sent: number) => void,
  signalOrOpts?: AbortSignal | { signal?: AbortSignal; headers?: Record<string, string> },
  // The two trailing parameters exist for the test: a fake POST fails on
  // schedule, and a no-op sleep keeps the backoff from adding seconds to the
  // suite. No caller passes them.
  post?: (offset: number) => Promise<Response>,
  sleep: (ms: number) => Promise<void> = (ms) => new Promise((r) => setTimeout(r, ms)),
): Promise<T> {
  if (file.size === 0) throw new ApiError(400, "文件是空的")
  const signal = signalOrOpts instanceof AbortSignal ? signalOrOpts : signalOrOpts?.signal
  const extraHeaders = signalOrOpts instanceof AbortSignal ? undefined : signalOrOpts?.headers
  const hex = (bytes: Uint8Array) => Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("")
  const id = hex(crypto.getRandomValues(new Uint8Array(16)))
  const send = post ?? (async (offset: number) => {
    const body = file.slice(offset, offset + CHUNK)
    const headers: Record<string,string> = { "content-type": "application/octet-stream", "X-Upload-Id": id, ...extraHeaders }
    if (crypto.subtle) {
      headers["X-Chunk-SHA256"] = hex(new Uint8Array(await crypto.subtle.digest("SHA-256", await body.arrayBuffer())))
    }
    return request(uploadPath(path, offset, file.size), { method: "POST", headers, body, signal })
  })
  let last: Response | null = null
  for (let offset = 0; offset < file.size; offset += CHUNK) {
    // A chunk boundary is a genuine stopping point: the hub applies nothing until
    // the last piece lands, and `offset = 0` truncates whatever an abandoned
    // attempt left behind, so aborting here leaves the state unchanged.
    if (signal?.aborted) throw new DOMException("aborted", "AbortError")
    let res: Response
    for (let attempt = 0; ; attempt++) {
      try {
        res = await send(offset)
        if (res.ok) break
        if (res.status >= 500 || res.status === 429) {
          if (attempt < 2) {
            await sleep(attempt === 0 ? 500 : 1500)
            // The backoff may be exactly when the operator gives up.
            if (signal?.aborted) throw new DOMException("aborted", "AbortError")
            continue
          }
        }
        // Exhausted retries, or a 4xx the same bytes cannot fix.
        throw refusal(res.status, await res.text())
      } catch (e) {
        // Abort is the operator's choice, not a fault to retry -- and the
        // request timeout arrives here under the same name; the ApiError above
        // must also leave through, not loop again.
        if (e instanceof ApiError || (e as Error).name === "AbortError") throw e
        // A thrown fetch is a network-level failure: the request may never have
        // arrived, which is precisely the transient kind.
        if (attempt >= 2) throw e
        await sleep(attempt === 0 ? 500 : 1500)
        if (signal?.aborted) throw new DOMException("aborted", "AbortError")
      }
    }
    last = res
    onProgress?.(Math.min(offset + CHUNK, file.size))
  }
  return last!.json()
}

/**
 * Where the last piece of a file of `size` bytes begins. The hub applies an
 * upload the moment that piece lands, so a caller whose upload has consequences
 * it cannot take back treats everything from this offset on differently.
 */
export function lastChunkOffset(size: number): number {
  return Math.floor(Math.max(size - 1, 0) / CHUNK) * CHUNK
}

/**
 * What to do when a restore upload ends without the page reloading.
 *
 * `"mismatch"`: the hub refused to replace the database with a backup that
 * fails the checksum it was taken with, and copied nothing. That refusal is
 * the operator's to overrule, so it is not a message to show and forget --
 * the dialog stays and asks; the same file is then uploaded again with the
 * answer (`force=true` -- the one spelling a query string reads as true).
 *
 * `"info"` / `"error"`: the one upload whose answer can go missing after the
 * hub has already acted on it. Up to the last piece nothing is applied, so an
 * abort or a timeout there really did leave the database alone. The last piece
 * is different: the hub applies a complete upload whether or not this tab is
 * still listening, and its response is the only thing that says which way it
 * went. Without that response the outcome is unknown and is reported as
 * unknown -- "cancelled, nothing changed" about a database that has just been
 * replaced is the one wrong answer here. A response that did arrive is the
 * hub's own verdict, and is passed on as it stands.
 */
export function restoreOutcome(
  lastPieceSent: boolean,
  e: unknown,
): { tone: "error" | "info" | "mismatch"; text: string } {
  if (e instanceof ApiError) {
    return e.code === "checksum_mismatch" ? { tone: "mismatch", text: e.message } : { tone: "error", text: e.message }
  }
  if (lastPieceSent) {
    return { tone: "info", text: "没能确认恢复结果：备份已发完，恢复可能已经完成。请刷新页面确认；若被登出，重新登录即可" }
  }
  const err = e as Error
  if (err.name !== "AbortError") return { tone: "error", text: err.message }
  return { tone: "info", text: err.message === TIMED_OUT ? "请求超时，数据库没有改动" : "已取消，数据库没有改动" }
}

/**
 * Live node list. Uses the WebSocket the hub pushes every two seconds, falling
 * back to polling if it cannot be established. Disabled while signed out so
 * the login screen does not open background streams or poll 401s.
 */
export function useNodes(enabled = true) {
  const [nodes, setNodes] = useState<Node[] | null>(null)
  // null until a frame reports it. The panel treats an explicit false as the
  // session no longer being an admin one, so an unanswered first fetch must not
  // read as that; see App.tsx.
  const [admin, setAdmin] = useState<boolean | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [reload, setReload] = useState(0)

  useEffect(() => {
    if (!enabled) return
    let socket: WebSocket | null = null
    let poll: ReturnType<typeof setInterval> | null = null
    let retry: ReturnType<typeof setTimeout> | null = null
    let closed = false

    const stop = () => {
      closed = true
      socket?.close()
      if (poll) {
        clearInterval(poll)
        poll = null
      }
      if (retry) {
        clearTimeout(retry)
        retry = null
      }
    }

    const fetchOnce = () =>
      api<{ nodes: Node[]; admin: boolean }>("/nodes")
        .then((d) => {
          setNodes(d.nodes)
          setAdmin(d.admin)
          setError(null)
        })
        .catch((e: Error) => {
          setError(e.message)
          // With the public page switched off, a revoked session receives a 401
          // here and on the stream, so the frame that would report admin=false
          // never arrives and the panel would retain the list it already had.
          if (e instanceof ApiError && e.status === 401) {
            stop()
            setAdmin(false)
          }
        })

    fetchOnce()

    const url = `${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/api/ws`
    // A hub restart closes every stream. Without reconnecting, a page that
    // outlives a deploy would remain on the fallback poll for the rest of its
    // life, refreshing at a fifth of the live rate with no indication.
    const connect = () => {
      if (closed) return
      try {
        socket = new WebSocket(url)
      } catch {
        poll ??= setInterval(fetchOnce, 5000)
        return
      }
      socket.onmessage = (event) => {
        const frame = JSON.parse(event.data)
        setNodes(frame.nodes)
        setAdmin(frame.admin)
        setError(null)
        // The stream has returned; the poll was only covering for it.
        if (poll) {
          clearInterval(poll)
          poll = null
        }
      }
      socket.onerror = () => socket?.close()
      socket.onclose = () => {
        if (closed) return
        poll ??= setInterval(fetchOnce, 5000)
        retry = setTimeout(connect, 5000)
      }
    }
    connect()

    return stop
  }, [reload, enabled])

  return { nodes, admin, error, refresh: () => setReload((n) => n + 1) }
}
