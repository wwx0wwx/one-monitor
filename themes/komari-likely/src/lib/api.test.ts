import { expect, test } from "vitest"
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

// What fetch rejects with when there is no route to the hub: a TypeError with
// the browser's own English message. The page says it in its own words.
test("a request that cannot reach the hub says so, in the page's language", async () => {
  const fetch_ = globalThis.fetch
  globalThis.fetch = (async () => { throw new TypeError("Failed to fetch") }) as typeof fetch
  try {
    await expect(api("/me")).rejects.toMatchObject({ status: 0, message: "连不上服务器：网络断了，或服务器没有响应" })
  } finally {
    globalThis.fetch = fetch_
  }
})

test("speedSeriesFor aggregates only the requested node subset", () => {
  clearSpeedSamples()
  const a = { ...node, id: 1, online: true, metrics: { ...node.metrics!, net_rx: 100, net_tx: 50 } }
  const b = { ...node, id: 2, online: true, metrics: { ...node.metrics!, net_rx: 300, net_tx: 150 } }
  recordSpeedSample([a, b])
  expect(speedSeriesFor([a, b])).toEqual([{ rx: 400, tx: 200 }])
  expect(speedSeriesFor([a])).toEqual([{ rx: 100, tx: 50 }])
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

  expect(dec.apply({ type: "delta", v: 2, rev: 3, base: 99, seq: 100, ts: 1010, u: [] })).toBe("resync")
  expect(dec.apply({ nodes: [baseNode], admin: false })).toEqual({ nodes: [baseNode], admin: false })
})
