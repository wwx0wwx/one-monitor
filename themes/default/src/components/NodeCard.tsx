import { memo } from "react"
import { ArrowDown, ArrowUp } from "lucide-react"

import { Badge } from "@/components/ui/badge"
import { Card } from "@/components/ui/card"
import { Meter } from "@/components/Meter"
import type { Node } from "@/lib/api"
import { bytes, daysUntil, FOREVER, osName, pair, percent, rate, uptime } from "@/lib/format"
import { cn } from "@/lib/utils"

/** Which direction the plan meters, matching the node's traffic_mode. */
export function monthUsage(node: Node): number {
  const { month_rx: rx, month_tx: tx } = node
  switch (node.traffic_mode) {
    case "up":
      return tx
    case "down":
      return rx
    case "max":
      return Math.max(rx, tx)
    default:
      return rx + tx
  }
}

// A node that has reported once has told the hub its shape -- cores, memory,
// disk -- and the hub retains its traffic totals whether connected or not. A node
// that never connected is the only case with nothing to show.
export function deployed(node: Node) {
  return node.cpu_cores > 0 || node.mem_total > 0
}

/**
 * The dot plus how long the machine has been up, or once it is gone, how long it
 * has been absent -- the first question asked of an offline node. Both are
 * durations, so the badge keeps its shape either way.
 */
export function Status({ node }: { node: Node }) {
  const down = node.last_seen ? Date.now() / 1000 - node.last_seen : 0
  const label = node.online
    ? `在线 · 已开机 ${node.metrics ? uptime(node.metrics.uptime) : ""}`
    : deployed(node)
      ? `离线 ${down >= 60 ? uptime(down) : ""}`
      : "未接入"
  return (
    // Muted once it stops reporting: the figures on the page are genuine, merely
    // no longer current.
    <Badge
      variant="outline"
      className={cn("tnum shrink-0 gap-1.5 font-normal", !node.online && "text-muted-foreground")}
    >
      <span className={cn("size-1.5 rounded-full", node.online ? "bg-foreground" : "bg-muted-foreground/40")} />
      {label.trim()}
    </Badge>
  )
}

/** Where the machine is, in the same shape as the badge next to it. */
export function Country({ node }: { node: Node }) {
  if (!node.country) return null
  return (
    <Badge variant="outline" className="shrink-0 font-normal text-muted-foreground">
      {node.country}
    </Badge>
  )
}

/** The operator's own badges for the machine -- specs, billing, whatever --
 * split on semicolons exactly as they were entered. Shared by the card and the
 * detail page, which own their spacing through `className`. */
export function Tags({ node, className = "mt-2" }: { node: Node; className?: string }) {
  // Deduped: an operator entering the same badge twice would otherwise render
  // two chips and two identical keys.
  const tags = [...new Set(node.tag?.split(";").map((t) => t.trim()).filter(Boolean) ?? [])]
  if (!tags.length) return null
  return (
    <div className={`${className} flex flex-wrap gap-1`}>
      {tags.map((tag) => (
        <Badge
          key={tag}
          variant="secondary"
          className="max-w-40 min-w-0 truncate px-1.5 py-0 text-[10px] font-normal text-muted-foreground"
        >
          {tag}
        </Badge>
      ))}
    </div>
  )
}

// Traffic uses the plan's own counting rule, so the bar matches the quota the
// node is billed against.
function trafficFoot(node: Node) {
  return node.traffic_limit > 0
    ? pair(monthUsage(node), node.traffic_limit)
    : `${bytes(monthUsage(node))} / ${FOREVER}`
}

// A dated one-time purchase still counts down to its expiry date; only an
// undated one-time purchase shows 「一次性」.
function Expiry({ node }: { node: Node }) {
  const days = daysUntil(node.expires_at)
  if (days === null) {
    if (node.billing_cycle === "once") {
      return <span className="text-xs text-muted-foreground" title="一次性付费，无到期日">一次性</span>
    }
    return <span className="text-xs text-muted-foreground" title="永不到期">{FOREVER}</span>
  }
  const tone = days < 0 ? "text-destructive" : days <= 7 ? "text-warn" : "text-muted-foreground"
  return (
    <span className={cn("tnum text-xs", tone)}>
      {days < 0 ? `已过期 ${-days} 天` : `${days} 天后到期`}
    </span>
  )
}

type NodeCardProps = { node: Node; onOpen: (id: number) => void; authed?: boolean }

function sameNodeCard(a: NodeCardProps, b: NodeCardProps): boolean {
  if (a.authed !== b.authed || a.onOpen !== b.onOpen) return false
  const na = a.node
  const nb = b.node
  if (na === nb) return true
  if (
    na.id !== nb.id || na.name !== nb.name || na.online !== nb.online || na.last_seen !== nb.last_seen ||
    na.country !== nb.country || na.tag !== nb.tag || na.os !== nb.os || na.virt !== nb.virt || na.arch !== nb.arch ||
    na.cpu_cores !== nb.cpu_cores || na.mem_total !== nb.mem_total || na.disk_total !== nb.disk_total ||
    na.total_rx !== nb.total_rx || na.total_tx !== nb.total_tx ||
    na.month_rx !== nb.month_rx || na.month_tx !== nb.month_tx || na.traffic_limit !== nb.traffic_limit || na.traffic_mode !== nb.traffic_mode ||
    na.billing_cycle !== nb.billing_cycle || na.expires_at !== nb.expires_at || na.billing_hidden !== nb.billing_hidden
  ) return false
  const ma = na.metrics
  const mb = nb.metrics
  if (ma === mb) return true
  if (!ma || !mb) return false
  return (
    ma.cpu === mb.cpu && ma.uptime === mb.uptime &&
    ma.mem_used === mb.mem_used && ma.mem_total === mb.mem_total &&
    ma.disk_used === mb.disk_used && ma.disk_total === mb.disk_total &&
    ma.net_rx === mb.net_rx && ma.net_tx === mb.net_tx &&
    ma.load[0] === mb.load[0] && ma.load[1] === mb.load[1] && ma.load[2] === mb.load[2]
  )
}

function fmtPct(v: number) {
  const clamped = Math.min(100, Math.max(0, v))
  return `${clamped < 10 ? clamped.toFixed(1) : clamped.toFixed(0)}%`
}

function NodeCardImpl({ node, onOpen, authed = false }: NodeCardProps) {
  const m = node.metrics
  const offline = !node.online && deployed(node)
  const statusText = node.online ? "在线" : offline ? "离线" : "未接入"
  const days = !node.billing_hidden ? daysUntil(node.expires_at) : null
  const expiryLabel = days === null ? "" : days < 0 ? `已过期 ${-days} 天` : `${days} 天后到期`
  const cardLabel = [
    node.name,
    statusText,
    m ? `CPU ${fmtPct(m.cpu)}` : "",
    m ? `内存 ${fmtPct(percent(m.mem_used, m.mem_total))}` : "",
    m ? `硬盘 ${fmtPct(percent(m.disk_used, m.disk_total))}` : "",
    expiryLabel,
  ].filter(Boolean).join("，")

  return (
    <Card
      onClick={() => onOpen(node.id)}
      // min-w-0: a grid item sizes to its content unless told otherwise, and the
      // OS line below does not wrap, so on a phone the card would grow past its
      // column and scroll the page sideways. The truncate inside only takes effect
      // once the card is allowed to be narrower.
      className={cn(
        "card-auto-vis h-full min-w-0 cursor-pointer gap-0 p-4 transition-all hover:border-ring",
        offline && "opacity-75 hover:opacity-100",
      )}
      role="button"
      aria-label={cardLabel}
      tabIndex={0}
      onKeyDown={(e) => (e.key === "Enter" || e.key === " ") && (e.preventDefault(), onOpen(node.id))}
    >
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0">
          <div className="flex min-w-0 items-center gap-1.5">
            <h3 className="truncate font-medium" title={node.name}>{node.name}</h3>
            <Country node={node} />
          </div>
          <p className="mt-1 truncate text-xs text-muted-foreground">
            {node.os ? osName(node.os) : "等待首次上报"}
            {node.virt && node.virt !== "none" ? ` · ${node.virt}` : ""}
            {node.arch ? ` · ${node.arch}` : ""}
          </p>
          <Tags node={node} />
        </div>
        {/* State right, identity left, one line each. */}
        <div className="flex shrink-0 flex-col items-end gap-1">
          <Status node={node} />
          {!node.billing_hidden && <Expiry node={node} />}
        </div>
      </div>

      {/* One layout for both states: a disconnected node still knows its
          cores, memory, disk size and traffic totals, and showing those with
          the live figures blank beats a stretched card with one line in it. */}
      {deployed(node) ? (
        <>
          <div className="my-4 grid grid-cols-2 gap-x-4 gap-y-4">
            {/* The core count belongs beside the word CPU: it is what the
                percentage and the load averages are both measured against. */}
            <Meter
              label={`CPU ${node.cpu_cores} 核`}
              pct={m ? m.cpu : null}
              foot={m ? `负载 ${m.load.map((n) => n.toFixed(2)).join(" ")}` : "—"}
            />
            <Meter
              label="内存"
              pct={m ? percent(m.mem_used, m.mem_total) : null}
              foot={m ? pair(m.mem_used, m.mem_total) : bytes(node.mem_total)}
            />
            <Meter
              label="硬盘"
              pct={m ? percent(m.disk_used, m.disk_total) : null}
              foot={m ? pair(m.disk_used, m.disk_total) : bytes(node.disk_total)}
            />
            <Meter
              label="流量"
              pct={node.traffic_limit > 0 ? percent(monthUsage(node), node.traffic_limit) : null}
              empty={FOREVER}
              foot={trafficFoot(node)}
            />
          </div>

          <div className="mt-auto grid grid-cols-2 gap-x-4 gap-y-2 border-t pt-4 text-xs">
            <span className="tnum inline-flex items-center gap-1.5" title="当前下行 / 入站速率">
              <ArrowDown className="size-3 text-muted-foreground" />
              {m ? rate(m.net_rx) : "—"}
            </span>
            <span className="tnum inline-flex items-center gap-1.5" title="当前上行 / 出站速率">
              <ArrowUp className="size-3 text-muted-foreground" />
              {m ? rate(m.net_tx) : "—"}
            </span>
            <span className="tnum inline-flex items-center gap-1.5 text-muted-foreground" title="累计下行 / 入站流量">
              <ArrowDown className="size-3" />
              {bytes(node.total_rx)}
            </span>
            <span className="tnum inline-flex items-center gap-1.5 text-muted-foreground" title="累计上行 / 出站流量">
              <ArrowUp className="size-3" />
              {bytes(node.total_tx)}
            </span>
          </div>
        </>
      ) : (
        /* Expiry already sits in the top-right corner beside Status; do not
           render a second copy here. */
        <p className="mt-3 text-sm leading-relaxed text-muted-foreground">
          {authed ? "还没有接入。在后台生成安装命令并执行一次。" : "等待节点上线"}
        </p>
      )}
    </Card>
  )
}

export const NodeCard = memo(NodeCardImpl, sameNodeCard)
