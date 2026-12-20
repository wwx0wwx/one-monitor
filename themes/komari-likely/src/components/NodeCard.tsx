import { memo } from "react"
import { Badge } from "@/components/ui/badge"
import { Card } from "@/components/ui/card"
import { Flag } from "@/components/Flag"
import { Meter } from "@/components/Meter"
import { OsIcon } from "@/components/OsIcon"
import type { Node } from "@/lib/api"
import { bytes, CYCLES, daysUntil, FOREVER, money, pair, percent, rate, uptime } from "@/lib/format"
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
 * The machine's state as a word in the colour that word reads in: green for
 * alive, red for gone, the neutral outline for a machine that never connected,
 * which neither colour describes. How long it has been that way lives beside
 * the renewal in the card's corner instead.
 */
export function Status({ node }: { node: Node }) {
  const tone = node.online
    ? "border-transparent bg-green-100 text-green-700 dark:bg-green-900/60 dark:text-green-200"
    : deployed(node)
      ? "border-transparent bg-red-100 text-red-700 dark:bg-red-900/60 dark:text-red-200"
      : "text-muted-foreground"
  return (
    <Badge variant="outline" className={cn("shrink-0 font-normal", tone)}>
      {node.online ? "在线" : deployed(node) ? "离线" : "未接入"}
    </Badge>
  )
}

/** How long the machine has been up -- or once it stops reporting, how long it
 *  has been gone. Both are durations, and the word out front says which.
 *
 * `emph` is the card's corner: the whole phrase on one line, larger and bold,
 * against the renewal column opposite. */
export function Uptime({ node, emph }: { node: Node; emph?: boolean }) {
  // Never-connected nodes carry no uptime or outage duration; Status already
  // labels them 「未接入」, so rendering 「离线」 beside it contradicts itself.
  if (!node.online && !deployed(node)) return null
  const down = node.last_seen ? Date.now() / 1000 - node.last_seen : 0
  const text = node.online
    ? node.metrics
      ? `已开机 ${uptime(node.metrics.uptime)}`
      : "在线"
    : down >= 60
      ? `离线 ${uptime(down)}`
      : "离线"
  return (
    <span className={cn("tnum shrink-0", emph ? "text-sm font-medium" : "text-xs text-muted-foreground")}>
      {text}
    </span>
  )
}

/** The operator's own badges for the machine -- specs, billing, whatever --
 * split on semicolons exactly as they were entered. Shared by the card and the
 * detail page, which own their spacing through `className`.
 *
 * `reserve` holds two rows of badges open on the card whether the operator
 * wrote none, one line or two, so every card stands the same height and no
 * badge is ever cut; the detail page wraps without reservation, because there
 * all of them belong. */
export function Tags({ node, className = "mt-2", reserve }: { node: Node; className?: string; reserve?: boolean }) {
  // Deduped: the operator can save the same tag twice, and identical tags
  // mean identical keys -- React warns and keeps only the first of each pair.
  const tags = [...new Set(node.tag?.split(";").map((t) => t.trim()).filter(Boolean) ?? [])]
  if (!tags.length && !reserve) return null
  return (
    <div className={`${className} flex flex-wrap gap-1 ${reserve ? "min-h-[38px] content-center" : ""}`}>
      {/* max-w-40 + truncate on each badge: an unbroken tag (a long model
          number, a URL) must clip with an ellipsis, not push its card past the
          column the grid gave it. */}
      {tags.map((tag) => (
        <Badge key={tag} variant="secondary" className="max-w-40 min-w-0 truncate px-1.5 py-0 text-[10px] font-normal text-muted-foreground">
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
      return <span className="tnum text-xs text-muted-foreground" title="一次性付费，无到期日">一次性</span>
    }
    return <span className="tnum text-xs text-muted-foreground" title="永不到期">{FOREVER}</span>
  }
  // 12px small text needs >= 4.5:1 on both light and dark surfaces: -700 on light, -400 on dark.
  const tone = days < 0
    ? "text-red-700 dark:text-red-400"
    : days <= 7
      ? "text-orange-700 dark:text-orange-400"
      : "text-muted-foreground"
  return (
    <span className={cn("tnum text-xs", tone)}>
      {days < 0 ? `已过期 ${-days} 天` : `${days} 天后到期`}
    </span>
  )
}

/** What the machine costs, in the plan's own words for its billing cycle. */
function Price({ node }: { node: Node }) {
  return (
    <span className="tnum text-xs text-muted-foreground">
      {node.price > 0
        ? `${money(node.price, node.currency)} / ${CYCLES[node.billing_cycle] ?? node.billing_cycle}`
        : "免费"}
    </span>
  )
}

/** Which of the card's own entries the operator left on. */
export type CardShow = { swap: boolean; speed: boolean; billing: boolean }

const SHOW_ALL: CardShow = { swap: true, speed: true, billing: true }

type NodeCardProps = {
  node: Node
  onOpen: (id: number) => void
  show?: CardShow
  authed?: boolean
}

function sameNodeCard(a: NodeCardProps, b: NodeCardProps): boolean {
  if (a.authed !== b.authed || a.onOpen !== b.onOpen) return false
  if (a.show?.swap !== b.show?.swap || a.show?.speed !== b.show?.speed || a.show?.billing !== b.show?.billing) return false
  const na = a.node
  const nb = b.node
  if (na === nb) return true
  if (
    na.id !== nb.id || na.name !== nb.name || na.online !== nb.online || na.last_seen !== nb.last_seen ||
    na.country !== nb.country || na.tag !== nb.tag || na.os !== nb.os ||
    na.cpu_cores !== nb.cpu_cores || na.mem_total !== nb.mem_total || na.swap_total !== nb.swap_total || na.disk_total !== nb.disk_total ||
    na.month_rx !== nb.month_rx || na.month_tx !== nb.month_tx || na.traffic_limit !== nb.traffic_limit || na.traffic_mode !== nb.traffic_mode ||
    na.price !== nb.price || na.currency !== nb.currency || na.billing_cycle !== nb.billing_cycle || na.expires_at !== nb.expires_at ||
    na.billing_hidden !== nb.billing_hidden
  ) return false
  const ma = na.metrics
  const mb = nb.metrics
  if (ma === mb) return true
  if (!ma || !mb) return false
  return (
    ma.cpu === mb.cpu && ma.uptime === mb.uptime &&
    ma.mem_used === mb.mem_used && ma.mem_total === mb.mem_total &&
    ma.swap_used === mb.swap_used && ma.disk_used === mb.disk_used && ma.disk_total === mb.disk_total &&
    ma.net_rx === mb.net_rx && ma.net_tx === mb.net_tx &&
    ma.load[0] === mb.load[0] && ma.load[1] === mb.load[1] && ma.load[2] === mb.load[2]
  )
}

function fmtPct(v: number) {
  const clamped = Math.min(100, Math.max(0, v))
  return `${clamped < 10 ? clamped.toFixed(1) : clamped.toFixed(0)}%`
}

function NodeCardImpl({ node, onOpen, show = SHOW_ALL, authed = false }: NodeCardProps) {
  const m = node.metrics
  const offline = !node.online && deployed(node)
  const statusText = node.online ? "在线" : offline ? "离线" : "未接入"
  const days = show.billing && !node.billing_hidden ? daysUntil(node.expires_at) : null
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
      // name and badges inside do not wrap, so on a phone the card would grow
      // past its column and scroll the page sideways. The truncate inside only
      // takes effect once the card is allowed to be narrower.
      className={cn(
        "card-auto-vis h-full min-w-0 cursor-pointer gap-0 p-4 transition-all duration-200 hover:-translate-y-0.5 hover:border-foreground/20 hover:shadow-md",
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
            <Flag country={node.country} />
            <OsIcon os={node.os} />
            <h3 className="truncate font-medium" title={node.name}>{node.name}</h3>
          </div>
          {/* Where the OS line was: the operator's own badges carry the line,
              held mid-way between the name and the numbers. The version and
              codename the mark cannot show stay in its tooltip. */}
          <Tags node={node} className="mt-3" reserve />
        </div>
        {/* State right, identity left, one line each. */}
        <div className="flex shrink-0 items-start">
          <Status node={node} />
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
            {/* A machine without swap is stating a fact, so its meter says so
                rather than hiding the cell. */}
            {show.swap && (
              <Meter
                label="SWAP"
                pct={m && node.swap_total > 0 ? percent(m.swap_used, node.swap_total) : null}
                foot={node.swap_total > 0 ? (m ? pair(m.swap_used, node.swap_total) : bytes(node.swap_total)) : "未启用"}
              />
            )}
            <Meter
              label="流量"
              pct={node.traffic_limit > 0 ? percent(monthUsage(node), node.traffic_limit) : null}
              empty={FOREVER}
              foot={trafficFoot(node)}
            />
            {/* A rate has no ceiling to fill a bar against, so no track: the
                two directions stack under the word, down first, so neither
                truncates in half a card. */}
            {show.speed && (
              <div className="grid min-w-0 grid-cols-[auto_1fr] items-baseline gap-x-2 gap-y-0.5 text-xs">
                <span className="text-muted-foreground">网速</span>
                <span className="tnum truncate font-medium" title="下行 / 入站">{m ? `↓ ${rate(m.net_rx)}` : "—"}</span>
                {m && (
                  <>
                    <span aria-hidden />
                    <span className="tnum truncate text-muted-foreground" title="上行 / 出站">↑ {rate(m.net_tx)}</span>
                  </>
                )}
              </div>
            )}
          </div>

          {/* How long it has run lower left, what it costs and when lower
              right. */}
          <div className="mt-auto flex items-end justify-between gap-3 border-t pt-3">
            <Uptime node={node} emph />
            {show.billing && !node.billing_hidden && (
              <div className="flex shrink-0 flex-col items-end gap-0.5">
                <Expiry node={node} />
                <Price node={node} />
              </div>
            )}
          </div>
        </>
      ) : (
        <div className="mt-3 flex flex-1 flex-col">
          <p className="text-sm leading-relaxed text-muted-foreground">
            {authed ? "还没有接入。在后台生成安装命令并执行一次。" : "等待节点上线"}
          </p>
          {/* What it costs and when it falls due are the operator's entries,
              known before the machine ever reports -- and the reason such a
              server can already sit in 即将到期. */}
          {show.billing && !node.billing_hidden && (
            <div className="mt-auto flex justify-end border-t pt-3">
              <div className="flex flex-col items-end gap-0.5">
                <Expiry node={node} />
                <Price node={node} />
              </div>
            </div>
          )}
        </div>
      )}
    </Card>
  )
}

export const NodeCard = memo(NodeCardImpl, sameNodeCard)
