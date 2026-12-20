import { Flag } from "@/components/Flag"
import { deployed, monthUsage, type CardShow } from "@/components/NodeCard"
import { OsIcon } from "@/components/OsIcon"
import { Card } from "@/components/ui/card"
import type { Node } from "@/lib/api"
import { bytes, daysUntil, FOREVER, pair, percent, rate } from "@/lib/format"
import { cn } from "@/lib/utils"

function barColor(pct: number) {
  if (pct >= 80) return "bg-red-600"
  if (pct >= 60) return "bg-orange-500"
  return "bg-green-600"
}

function MiniBar({ pct, title }: { pct: number | null; title?: string }) {
  if (pct === null) return <span className="tnum text-xs text-muted-foreground">—</span>
  const clamped = Math.min(100, Math.max(0, pct))
  return (
    <div className="min-w-[68px]" title={title}>
      <div className="tnum text-xs font-medium">{clamped < 10 ? clamped.toFixed(1) : clamped.toFixed(0)}%</div>
      <div className="mt-1 h-1.5 w-full overflow-hidden rounded-full bg-muted">
        <div
          className={cn("h-full rounded-full transition-[width,background-color] duration-300", barColor(clamped))}
          style={{ width: `${clamped}%` }}
        />
      </div>
    </div>
  )
}

function ExpiryCell({ node }: { node: Node }) {
  const days = daysUntil(node.expires_at)
  if (days === null) {
    if (node.billing_cycle === "once") {
      return <span className="text-xs text-muted-foreground">一次性</span>
    }
    return <span className="text-xs text-muted-foreground">{FOREVER}</span>
  }
  const tone = days < 0
    ? "text-red-700 dark:text-red-400"
    : days <= 7
      ? "text-orange-700 dark:text-orange-400"
      : "text-muted-foreground"
  return (
    <span className={cn("tnum whitespace-nowrap text-xs", tone)}>
      {days < 0 ? `已过期 ${-days} 天` : `${days} 天`}
    </span>
  )
}

export function NodeTable({ nodes, onOpen, show }: {
  nodes: Node[]
  onOpen: (id: number) => void
  show: CardShow
}) {
  const showBilling = show.billing && nodes.some((n) => !n.billing_hidden)
  return (
    <Card className="overflow-x-auto p-0">
      <table className="w-full border-collapse text-left text-sm">
        <thead>
          <tr className="border-b text-xs text-muted-foreground">
            <th className="sticky left-0 z-20 min-w-[172px] max-w-[220px] bg-background/95 px-3 py-2.5 font-medium backdrop-blur-sm">
              服务器
            </th>
            <th className="whitespace-nowrap px-3 py-2.5 font-medium">系统</th>
            <th className="whitespace-nowrap px-3 py-2.5 font-medium">CPU</th>
            <th className="whitespace-nowrap px-3 py-2.5 font-medium">内存</th>
            <th className="whitespace-nowrap px-3 py-2.5 font-medium">硬盘</th>
            {show.speed && <th className="whitespace-nowrap px-3 py-2.5 font-medium">实时网速</th>}
            <th className="whitespace-nowrap px-3 py-2.5 font-medium">本月流量</th>
            {showBilling && <th className="whitespace-nowrap px-3 py-2.5 text-right font-medium">到期</th>}
          </tr>
        </thead>
        <tbody className="divide-y">
          {nodes.map((node) => {
            const m = node.metrics
            const attached = deployed(node)
            const offline = !node.online && attached
            const usedTraffic = monthUsage(node)
            const trafficPct = node.traffic_limit > 0 ? percent(usedTraffic, node.traffic_limit) : null
            const statusDot = node.online
              ? "bg-green-500"
              : offline
                ? "bg-red-500"
                : "bg-muted-foreground/40"
            const statusLabel = node.online ? "在线" : offline ? "离线" : "未接入"
            return (
              <tr
                key={node.id}
                tabIndex={0}
                onClick={() => onOpen(node.id)}
                onKeyDown={(e) => (e.key === "Enter" || e.key === " ") && (e.preventDefault(), onOpen(node.id))}
                className={cn(
                  "group cursor-pointer transition-colors hover:bg-muted/50 focus-visible:bg-muted/50 focus-visible:outline-none",
                  offline && "opacity-75 hover:opacity-100",
                )}
              >
                <td className="sticky left-0 z-10 min-w-[172px] max-w-[220px] bg-background/95 px-3 py-2.5 backdrop-blur-sm group-hover:bg-muted/80">
                  <div className="flex min-w-0 items-center gap-1.5">
                    <span className={cn("size-2 shrink-0 rounded-full", statusDot)} title={statusLabel} aria-label={statusLabel} />
                    <Flag country={node.country} />
                    <span className="truncate font-medium" title={node.name}>{node.name}</span>
                  </div>
                </td>
                <td className="whitespace-nowrap px-3 py-2.5">
                  {attached ? (
                    <span className="inline-flex items-center gap-1.5 text-xs text-muted-foreground">
                      <OsIcon os={node.os} />
                      <span className="tnum">{node.cpu_cores}C</span>
                    </span>
                  ) : (
                    <span className="text-xs text-muted-foreground">未接入</span>
                  )}
                </td>
                <td className="px-3 py-2.5">
                  <MiniBar
                    pct={m ? m.cpu : null}
                    title={m ? `负载 ${m.load.map((v) => v.toFixed(2)).join(" ")}` : undefined}
                  />
                </td>
                <td className="px-3 py-2.5">
                  <MiniBar
                    pct={m ? percent(m.mem_used, m.mem_total) : null}
                    title={m ? pair(m.mem_used, m.mem_total) : attached ? bytes(node.mem_total) : undefined}
                  />
                </td>
                <td className="px-3 py-2.5">
                  <MiniBar
                    pct={m ? percent(m.disk_used, m.disk_total) : null}
                    title={m ? pair(m.disk_used, m.disk_total) : attached ? bytes(node.disk_total) : undefined}
                  />
                </td>
                {show.speed && (
                  <td className="tnum whitespace-nowrap px-3 py-2.5 text-xs">
                    {m ? (
                      <div className="leading-tight">
                        <div title="下行 / 入站">↓ {rate(m.net_rx)}</div>
                        <div className="text-muted-foreground" title="上行 / 出站">↑ {rate(m.net_tx)}</div>
                      </div>
                    ) : (
                      <span className="text-muted-foreground">—</span>
                    )}
                  </td>
                )}
                <td className="tnum whitespace-nowrap px-3 py-2.5 text-xs">
                  <div>
                    {node.traffic_limit > 0
                      ? pair(usedTraffic, node.traffic_limit)
                      : `${bytes(usedTraffic)} / ${FOREVER}`}
                  </div>
                  {trafficPct !== null && (
                    <div className="mt-1 h-1.5 w-24 overflow-hidden rounded-full bg-muted">
                      <div
                        className={cn("h-full rounded-full", barColor(trafficPct))}
                        style={{ width: `${Math.min(100, Math.max(0, trafficPct))}%` }}
                      />
                    </div>
                  )}
                </td>
                {showBilling && (
                  <td className="whitespace-nowrap px-3 py-2.5 text-right">
                    {node.billing_hidden ? <span className="text-xs text-muted-foreground">—</span> : <ExpiryCell node={node} />}
                  </td>
                )}
              </tr>
            )
          })}
        </tbody>
      </table>
    </Card>
  )
}
