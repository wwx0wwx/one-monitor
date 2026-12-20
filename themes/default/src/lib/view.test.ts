import { expect, test } from "vitest"

import type { Node } from "./api.ts"
import { defaultViewMode, isOfflineNode, matchesSearch, pickBusiest, sortNodes } from "./view.ts"

function stubNode(overrides: Partial<Node> & { id: number; name: string }): Node {
  return {
    sort: overrides.id,
    public: true,
    online: true,
    country: "US",
    tag: "",
    group: "",
    last_seen: 1000,
    metrics: null,
    os: "Debian",
    kernel: "6.1",
    arch: "x86_64",
    virt: "kvm",
    cpu_name: "CPU",
    cpu_cores: 2,
    mem_total: 1000,
    swap_total: 0,
    disk_total: 1000,
    agent_version: "1",
    price: 0,
    currency: "USD",
    billing_cycle: "monthly",
    expires_at: null,
    traffic_limit: 0,
    traffic_mode: "sum",
    traffic_reset_day: 1,
    total_rx: 0,
    total_tx: 0,
    month_rx: 0,
    month_tx: 0,
    month_start: "",
    day_rx: 0,
    day_tx: 0,
    ...overrides,
  }
}

test("defaultViewMode switches to table at 24+ nodes unless user chose explicitly", () => {
  expect(defaultViewMode(null, 5)).toBe("cards")
  expect(defaultViewMode(null, 24)).toBe("table")
  expect(defaultViewMode("cards", 100)).toBe("cards")
  expect(defaultViewMode("table", 2)).toBe("table")
})

test("matchesSearch checks name, tag, group, and country", () => {
  const n = stubNode({ id: 1, name: "Frankfurt-01", tag: "NVMe;10G", group: "欧洲", country: "DE" })
  expect(matchesSearch(n, "")).toBe(true)
  expect(matchesSearch(n, "frank")).toBe(true)
  expect(matchesSearch(n, "nvme")).toBe(true)
  expect(matchesSearch(n, "欧洲")).toBe(true)
  expect(matchesSearch(n, "de")).toBe(true)
  expect(matchesSearch(n, "tokyo")).toBe(false)
})

test("isOfflineNode excludes never-connected nodes", () => {
  expect(isOfflineNode(stubNode({ id: 1, name: "up", online: true }))).toBe(false)
  expect(isOfflineNode(stubNode({ id: 2, name: "down", online: false, cpu_cores: 1 }))).toBe(true)
  expect(isOfflineNode(stubNode({ id: 3, name: "new", online: false, cpu_cores: 0, mem_total: 0 }))).toBe(false)
})

test("sortNodes orders by offline, cpu, mem, traffic ratio, and expiry", () => {
  const m = (cpu: number, memUsed: number) => ({
    uptime: 100, cpu, load: [0, 0, 0] as [number, number, number],
    mem_total: 1000, mem_used: memUsed, swap_total: 0, swap_used: 0,
    disk_total: 1000, disk_used: 100, net_rx: 0, net_tx: 0,
    total_rx: 0, total_tx: 0, month_rx: 0, month_tx: 0, tcp: 0, udp: 0, procs: 1,
  })
  const nodes = [
    stubNode({ id: 1, name: "a", online: true, metrics: m(15, 700), month_rx: 200, traffic_limit: 1000, expires_at: "2030-03-01" }),
    stubNode({ id: 2, name: "b", online: false, cpu_cores: 2, month_rx: 950, traffic_limit: 1000, expires_at: "2020-01-01" }),
    stubNode({ id: 3, name: "c", online: true, metrics: m(90, 300), month_rx: 400, traffic_limit: 0, expires_at: null }),
    stubNode({ id: 4, name: "d", online: false, cpu_cores: 0, mem_total: 0, billing_cycle: "once", expires_at: "2025-01-01" }),
  ]

  expect(sortNodes(nodes, "offline").map((n) => n.name)).toEqual(["b", "d", "a", "c"])
  expect(sortNodes(nodes, "cpu").map((n) => n.name)).toEqual(["c", "a", "b", "d"])
  expect(sortNodes(nodes, "mem").map((n) => n.name)).toEqual(["a", "c", "b", "d"])
  expect(sortNodes(nodes, "traffic").map((n) => n.name)).toEqual(["b", "a", "c", "d"])
  expect(sortNodes(nodes, "expiry").map((n) => n.name)).toEqual(["b", "d", "a", "c"])
})

test("pickBusiest skips NAT nodes when non-NAT servers are online", () => {
  const m = (cpu: number) => ({
    uptime: 100, cpu, load: [0, 0, 0] as [number, number, number],
    mem_total: 1000, mem_used: 100, swap_total: 0, swap_used: 0,
    disk_total: 1000, disk_used: 100, net_rx: 0, net_tx: 0,
    total_rx: 0, total_tx: 0, month_rx: 0, month_tx: 0, tcp: 0, udp: 0, procs: 1,
  })
  const natBusy = stubNode({ id: 1, name: "nat", nat: true, metrics: m(90) })
  const ded = stubNode({ id: 2, name: "ded", nat: false, metrics: m(25) })
  expect(pickBusiest([natBusy, ded])).toEqual({ node: ded, skippedNat: true })
  expect(pickBusiest([natBusy])).toEqual({ node: natBusy, skippedNat: false })
})
