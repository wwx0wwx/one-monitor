import { expect, test } from "vitest"

import type { Node } from "./api.ts"
import { appliedFilter, defaultViewMode, isOfflineNode, matchesSearch, pickBusiest, sortNodes } from "./filter.ts"

// The regression this file guards: `?group=` naming a filter the page no
// longer offers filtered every server out, and the empty list read as a site
// with no servers at all.

test("a filter the page offers is the one applied", () => {
  const offered = (name: string) => ["g1", "AS", "即将到期"].includes(name)
  expect(appliedFilter("g1", offered)).toBe("g1")
  expect(appliedFilter("AS", offered)).toBe("AS")
  expect(appliedFilter("即将到期", offered)).toBe("即将到期")
  // No filter asked for: every machine.
  expect(appliedFilter("", offered)).toBe("")
})

test("one that names no pill on the page is dropped, for every machine instead", () => {
  // A link to a group since renamed or removed.
  expect(appliedFilter("old-group", (name) => name === "g1")).toBe("")
  // A continent picked while region grouping was on, read after it was switched off.
  expect(appliedFilter("AS", () => false)).toBe("")
  // The expiring filter with its pill switched off, or nothing expiring.
  expect(appliedFilter("即将到期", () => false)).toBe("")
})

test("defaultViewMode picks compact table at 24+ nodes unless user chose explicitly", () => {
  expect(defaultViewMode(null, 6)).toBe("cards")
  expect(defaultViewMode(null, 23)).toBe("cards")
  expect(defaultViewMode(null, 24)).toBe("table")
  expect(defaultViewMode(null, 120)).toBe("table")
  expect(defaultViewMode("cards", 120)).toBe("cards")
  expect(defaultViewMode("table", 3)).toBe("table")
  expect(defaultViewMode("invalid", 30)).toBe("table")
})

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

test("matchesSearch checks name, tag, group, and country case-insensitively", () => {
  const n = stubNode({ id: 1, name: "Tokyo-Edge", tag: "CN2;GIA", group: "亚太", country: "JP" })
  expect(matchesSearch(n, "")).toBe(true)
  expect(matchesSearch(n, "edge")).toBe(true)
  expect(matchesSearch(n, "gia")).toBe(true)
  expect(matchesSearch(n, "亚太")).toBe(true)
  expect(matchesSearch(n, "jp")).toBe(true)
  expect(matchesSearch(n, "europe")).toBe(false)
})

test("isOfflineNode distinguishes outages from never-connected nodes", () => {
  expect(isOfflineNode(stubNode({ id: 1, name: "up", online: true }))).toBe(false)
  expect(isOfflineNode(stubNode({ id: 2, name: "down", online: false, cpu_cores: 2 }))).toBe(true)
  expect(isOfflineNode(stubNode({ id: 3, name: "pending", online: false, cpu_cores: 0, mem_total: 0 }))).toBe(false)
})

test("sortNodes sorts by offline, cpu, mem, traffic ratio, and expiry", () => {
  const m = (cpu: number, memUsed: number) => ({
    uptime: 100, cpu, load: [0, 0, 0] as [number, number, number],
    mem_total: 1000, mem_used: memUsed, swap_total: 0, swap_used: 0,
    disk_total: 1000, disk_used: 100, net_rx: 0, net_tx: 0,
    total_rx: 0, total_tx: 0, month_rx: 0, month_tx: 0, tcp: 0, udp: 0, procs: 1,
  })
  const nodes = [
    stubNode({ id: 1, name: "a", online: true, metrics: m(20, 800), month_rx: 100, traffic_limit: 1000, expires_at: "2030-05-01" }),
    stubNode({ id: 2, name: "b", online: false, cpu_cores: 2, month_rx: 900, traffic_limit: 1000, expires_at: "2020-01-01" }),
    stubNode({ id: 3, name: "c", online: true, metrics: m(85, 200), month_rx: 500, traffic_limit: 0, expires_at: null }),
    stubNode({ id: 4, name: "d", online: false, cpu_cores: 0, mem_total: 0, billing_cycle: "once", expires_at: "2025-01-01" }),
  ]

  expect(sortNodes(nodes, "offline").map((n) => n.name)).toEqual(["b", "d", "a", "c"])
  expect(sortNodes(nodes, "cpu").map((n) => n.name)).toEqual(["c", "a", "b", "d"])
  expect(sortNodes(nodes, "mem").map((n) => n.name)).toEqual(["a", "c", "b", "d"])
  expect(sortNodes(nodes, "traffic").map((n) => n.name)).toEqual(["b", "a", "c", "d"])
  expect(sortNodes(nodes, "expiry").map((n) => n.name)).toEqual(["b", "d", "a", "c"])
})

test("pickBusiest skips NAT nodes when non-NAT servers are online, and falls back otherwise", () => {
  const m = (cpu: number) => ({
    uptime: 100, cpu, load: [0, 0, 0] as [number, number, number],
    mem_total: 1000, mem_used: 100, swap_total: 0, swap_used: 0,
    disk_total: 1000, disk_used: 100, net_rx: 0, net_tx: 0,
    total_rx: 0, total_tx: 0, month_rx: 0, month_tx: 0, tcp: 0, udp: 0, procs: 1,
  })
  const natBusy = stubNode({ id: 1, name: "nat-lxc", nat: true, metrics: m(92) })
  const dedMid = stubNode({ id: 2, name: "ded-1", nat: false, metrics: m(35) })
  const dedLow = stubNode({ id: 3, name: "ded-2", nat: false, metrics: m(12) })

  expect(pickBusiest([natBusy, dedMid, dedLow])).toEqual({ node: dedMid, skippedNat: true })
  expect(pickBusiest([dedMid, dedLow])).toEqual({ node: dedMid, skippedNat: false })
  expect(pickBusiest([natBusy])).toEqual({ node: natBusy, skippedNat: false })
})
