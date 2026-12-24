import { expect, test, vi } from "vitest"
import {
  api,
  clearSpeedSamples,
  createStreamDecoder,
  recordSpeedSample,
  safeNodes,
  speedSeriesFor,
  type Node,
} from "./api.ts"

const node = { id: 1, metrics: { uptime: 100, cpu: 1, load: [0.1, 0.2, 0.3],
  mem_total: 1024, mem_used: 512, swap_total: 0, swap_used: 0, disk_total: 2048, disk_used: 1024,
  net_rx: 10, net_tx: 20, total_rx: 100, total_tx: 200, month_rx: 50, month_tx: 100,
  tcp: 3, udp: 4, procs: 20 } } as Node

test("a valid node passes through as the same object", () => {
  expect(safeNodes([node])[0]).toBe(node)
})

test("invalid live reports are isolated", () => {
  for (const patch of [{ load: null }, { load: [1, "bad", 3] }, { cpu: "bad" }, { net_rx: Infinity }]) {
    const bad = { ...node, metrics: { ...node.metrics, ...patch } } as unknown as Node
    const result = safeNodes([bad, node])
    expect(result[0].metrics).toBe(null)
    expect(result[1]).toBe(node)
  }
})

// The hub answers in milliseconds. A request still pending at fifteen seconds
// was dropped somewhere on the way, and the page has to say so rather than
// wait on the browser's own limits.
test("a request still pending after fifteen seconds is given up on, and said so", async () => {
  vi.useFakeTimers()
  const fetch_ = globalThis.fetch
  globalThis.fetch = ((_path: string, init?: RequestInit) =>
    new Promise<Response>((_, reject) => {
      init?.signal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")))
    })) as typeof fetch
  try {
    const pending = api("/nodes")
    await vi.advanceTimersByTimeAsync(14_999)
    let settled = false
    void pending.then(() => (settled = true), () => (settled = true))
    await Promise.resolve()
    expect(settled).toBe(false)
    await vi.advanceTimersByTimeAsync(1)
    await expect(pending).rejects.toMatchObject({ status: 0, message: "请求超时" })
  } finally {
    globalThis.fetch = fetch_
    vi.useRealTimers()
  }
})

test("an answer that arrives in time is never aborted, and leaves no timer behind", async () => {
  vi.useFakeTimers()
  const fetch_ = globalThis.fetch
  globalThis.fetch = (async () => new Response(JSON.stringify({ nodes: [] }), { status: 200 })) as typeof fetch
  try {
    expect(await api("/nodes")).toEqual({ nodes: [] })
    expect(vi.getTimerCount()).toBe(0)
  } finally {
    globalThis.fetch = fetch_
    vi.useRealTimers()
  }
})

test("a failure with no body and no reason phrase still names its status", async () => {
  // HTTP/2 dropped statusText, so a proxy's bodiless answer arrives as "".
  const fetch_ = globalThis.fetch
  globalThis.fetch = (async () => new Response("", { status: 502 })) as typeof fetch
  try {
    await expect(api("/nodes")).rejects.toMatchObject({ status: 502, message: "HTTP 502" })
  } finally {
    globalThis.fetch = fetch_
  }
})

test("a network failure is reported as that, in the page's language, and not as a timeout", async () => {
  // What fetch rejects with when there is no route to the hub: a TypeError with
  // the browser's own English message.
  const fetch_ = globalThis.fetch
  globalThis.fetch = (async () => { throw new TypeError("Failed to fetch") }) as typeof fetch
  try {
    await expect(api("/nodes")).rejects.toMatchObject({ status: 0, message: "连不上服务器：网络断了，或服务器没有响应" })
  } finally {
    globalThis.fetch = fetch_
  }
})

test("speedSeriesFor aggregates only the requested node subset", () => {
  clearSpeedSamples()
  const a = { ...node, id: 1, online: true, metrics: { ...node.metrics!, net_rx: 120, net_tx: 60 } }
  const b = { ...node, id: 2, online: true, metrics: { ...node.metrics!, net_rx: 280, net_tx: 140 } }
  recordSpeedSample([a, b])
  expect(speedSeriesFor([a, b])).toEqual([{ rx: 400, tx: 200 }])
  expect(speedSeriesFor([b])).toEqual([{ rx: 280, tx: 140 }])
  expect(speedSeriesFor([])).toEqual([{ rx: 0, tx: 0 }])
  clearSpeedSamples()
})

test("createStreamDecoder applies v2 full + delta frames, advances omitted nodes, and falls back to v1", () => {
  const dec = createStreamDecoder()
  const baseNode: Node = {
    ...node,
    id: 1,
    name: "jp-1",
    sort: 1,
    public: true,
    online: true,
    country: "JP",
    tag: "",
    group: "",
    last_seen: 1000,
    os: "Linux",
    kernel: "6.8",
    arch: "amd64",
    virt: "kvm",
    cpu_name: "EPYC",
    cpu_cores: 4,
    mem_total: 1024,
    swap_total: 512,
    disk_total: 2048,
    agent_version: "1.0.0",
    price: 0,
    currency: "USD",
    billing_cycle: "monthly",
    expires_at: null,
    traffic_limit: 0,
    traffic_mode: "both",
    traffic_reset_day: 1,
    total_rx: 100,
    total_tx: 200,
    month_rx: 50,
    month_tx: 100,
    month_start: "2026-12-01",
    day_rx: 10,
    day_tx: 20,
    metrics: { ...node.metrics!, swap_used: 64, disk_used: 1024 },
  }
  const idleNode: Node = { ...baseNode, id: 2, name: "us-2", metrics: { ...baseNode.metrics!, uptime: 500 } }

  const full = dec.apply({ type: "full", v: 2, rev: 3, seq: 10, ts: 1000, admin: true, nodes: [baseNode, idleNode] })
  expect(full).not.toBe("resync")
  expect((full as { nodes: Node[] }).nodes).toHaveLength(2)

  // Node 1 updates (swap/disk null = preserved); node 2 omitted (uptime advances by dt=4).
  const delta = dec.apply({
    type: "delta",
    v: 2,
    rev: 3,
    base: 10,
    seq: 11,
    ts: 1004,
    u: [[1, 1, 1004, 40, 60, 235, 600, null, null, 90, 80, 104, 15, 25, 35, 7, 8, 22]],
  })
  expect(delta).not.toBe("resync")
  const [n1, n2] = (delta as { nodes: Node[]; admin: boolean }).nodes
  expect(n1.total_rx).toBe(140)
  expect(n1.month_used).toBe(250)
  expect(n1.metrics?.cpu).toBe(23.5)
  expect(n1.metrics?.swap_used).toBe(64)
  expect(n1.metrics?.disk_used).toBe(1024)
  expect(n1.metrics?.load).toEqual([0.15, 0.25, 0.35])
  expect(n2.metrics?.uptime).toBe(504)

  // Sequence gap triggers resync.
  expect(dec.apply({ type: "delta", v: 2, rev: 3, base: 99, seq: 100, ts: 1010, u: [] })).toBe("resync")

  // Legacy v1 payload from older hub still works transparently.
  const v1 = dec.apply({ nodes: [baseNode], admin: false })
  expect(v1).toEqual({ nodes: [baseNode], admin: false })
})
