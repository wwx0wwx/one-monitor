import type { Node } from "./api"
import { daysUntil } from "./format"

/**
 * The filter a list is shown by, given what the address asked for.
 *
 * A filter is one of the pills on offer: a group, a region while region
 * grouping is on, the expiring one while something expires. Anything else in
 * the address names no pill -- a bookmark or a shared link to a group since
 * renamed or removed, a country picked before region grouping was switched
 * off, 「即将到期」 once nothing does. Filtering by it emptied the list, and an
 * empty list rendered as 「还没有服务器…添加第一台服务器」 with a summary of
 * 0 / 0: a site with servers, reading as one without any. Such a filter is
 * dropped, and the page shows every machine with 「全部」 marked, as though the
 * address carried none.
 */
export function appliedFilter(requested: string, offered: (name: string) => boolean): string {
  return requested && offered(requested) ? requested : ""
}

export type SortKey = "default" | "offline" | "cpu" | "mem" | "traffic" | "expiry"
export type ViewMode = "cards" | "table"

export const AUTO_TABLE_THRESHOLD = 24
export const VIEW_MODE_KEY = "view-mode"

/** Automatically defaults large fleets (24+ nodes) to compact table when the visitor has not picked a view. */
export function defaultViewMode(saved: string | null, totalNodes: number): ViewMode {
  if (saved === "cards" || saved === "table") return saved
  return totalNodes >= AUTO_TABLE_THRESHOLD ? "table" : "cards"
}

export function isOfflineNode(node: Pick<Node, "online" | "cpu_cores" | "mem_total">): boolean {
  return !node.online && (node.cpu_cores > 0 || node.mem_total > 0)
}

export function matchesSearch(
  node: Pick<Node, "name" | "tag" | "group" | "country">,
  query: string,
): boolean {
  const needle = query.trim().toLowerCase()
  if (!needle) return true
  return [node.name, node.tag, node.group, node.country].some((v) => v?.toLowerCase().includes(needle))
}

function billedMonthUsage(node: Pick<Node, "month_rx" | "month_tx" | "traffic_mode">): number {
  switch (node.traffic_mode) {
    case "up":
      return node.month_tx
    case "down":
      return node.month_rx
    case "max":
      return Math.max(node.month_rx, node.month_tx)
    default:
      return node.month_rx + node.month_tx
  }
}

export function sortNodes(nodes: readonly Node[], sort: SortKey): Node[] {
  const list = [...nodes]
  if (sort === "default") return list
  const tie = (a: Node, b: Node) => a.sort - b.sort || a.id - b.id
  if (sort === "offline") {
    const rank = (n: Node) => (isOfflineNode(n) ? 0 : !n.online ? 1 : 2)
    return list.sort((a, b) => rank(a) - rank(b) || tie(a, b))
  }
  if (sort === "cpu") {
    const val = (n: Node) => (n.online && n.metrics ? n.metrics.cpu : -1)
    return list.sort((a, b) => val(b) - val(a) || tie(a, b))
  }
  if (sort === "mem") {
    const val = (n: Node) => (n.online && n.metrics && n.metrics.mem_total > 0 ? n.metrics.mem_used / n.metrics.mem_total : -1)
    return list.sort((a, b) => val(b) - val(a) || tie(a, b))
  }
  if (sort === "traffic") {
    const ratio = (n: Node) => (n.traffic_limit > 0 ? billedMonthUsage(n) / n.traffic_limit : -1)
    return list.sort((a, b) => ratio(b) - ratio(a) || billedMonthUsage(b) - billedMonthUsage(a) || tie(a, b))
  }
  const exp = (n: Node) => {
    if (n.billing_hidden) return Number.POSITIVE_INFINITY
    const d = daysUntil(n.expires_at)
    return d === null ? Number.POSITIVE_INFINITY : d
  }
  return list.sort((a, b) => exp(a) - exp(b) || tie(a, b))
}

/**
 * Picks the online server with highest CPU, skipping NAT nodes (whose shared
 * host /proc readings permanently dominate the slot) whenever at least one
 * non-NAT server is online. Falls back to all online nodes if every online
 * machine is behind NAT.
 */
export function pickBusiest(nodes: readonly Node[]): { node: Node | null; skippedNat: boolean } {
  const online = nodes.filter((n) => n.online && n.metrics)
  const nonNat = online.filter((n) => !n.nat)
  const skippedNat = nonNat.length > 0 && nonNat.length < online.length
  const pool = nonNat.length > 0 ? nonNat : online
  const node = pool.reduce<Node | null>(
    (top, n) => (!top || n.metrics!.cpu > top.metrics!.cpu ? n : top),
    null,
  )
  return { node, skippedNat }
}
