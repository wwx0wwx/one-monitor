import { Activity, ArrowDown, ArrowDownUp, ArrowUp, Gauge, Server } from "lucide-react"

import { Card } from "@/components/ui/card"
import { deployed } from "@/components/NodeCard"
import { speedSeriesFor, type Node } from "@/lib/api"
import { bytes, rate } from "@/lib/format"
import { pickBusiest } from "@/lib/view"
import { cn } from "@/lib/utils"

function Tile({ icon: Icon, label, title, children }: {
  icon: typeof Server; label: string; title?: string; children: React.ReactNode
}) {
  return (
    <Card className="gap-0 p-3" title={title}>
      <div className="flex items-center gap-1.5 text-xs text-muted-foreground">
        <Icon className="size-3.5 shrink-0" />
        <span className="truncate">{label}</span>
      </div>
      {children}
    </Card>
  )
}

/**
 * In and out side by side, the form every traffic figure on this page takes.
 * Stacked below sm, where two tiles share a phone's width and "23.3 MB" has
 * roughly 70px available.
 */
function Flow({ down, up, className }: { down: string; up: string; className?: string }) {
  return (
    <div className={cn("tnum grid grid-cols-1 gap-x-2 sm:grid-cols-2", className)}>
      <span className="inline-flex items-center gap-1" title="下行 / 入站">
        <ArrowDown className="size-3 shrink-0 text-muted-foreground" />
        {down}
      </span>
      <span className="inline-flex items-center gap-1" title="上行 / 出站">
        <ArrowUp className="size-3 shrink-0 text-muted-foreground" />
        {up}
      </span>
    </div>
  )
}

/**
 * A bare polyline with no axes or tooltips: at this size only the shape is
 * legible, and recharts would bring a full chart's machinery for it. Series share
 * one scale so the two throughput lines remain comparable.
 */
function Spark({ series }: { series: { values: number[]; className: string }[] }) {
  const top = Math.max(...series.flatMap((s) => s.values), 1)
  const width = Math.max(...series.map((s) => s.values.length), 2) - 1
  return (
    <svg viewBox="0 0 100 24" preserveAspectRatio="none" className="h-7 w-full" aria-hidden>
      {series.map((s, i) => (
        <polyline
          key={i}
          className={s.className}
          fill="none"
          stroke="currentColor"
          strokeWidth={1.25}
          vectorEffect="non-scaling-stroke"
          points={s.values.map((v, x) => `${(x / width) * 100},${23 - (v / top) * 22}`).join(" ")}
        />
      ))}
    </svg>
  )
}

export function Summary({ offset, nodes, offlineOnly = false, onToggleOffline, onOpenNode }: {
  offset?: string
  nodes: Node[]
  offlineOnly?: boolean
  onToggleOffline?: () => void
  onOpenNode?: (id: number) => void
}) {
  const online = nodes.filter((n) => n.online)
  // A machine that has never reported is not down -- it was never up. Counted
  // apart, so that 「3 个离线」 names three machines that stopped, and a server
  // still waiting for its agent does not read as an outage.
  const offline = nodes.filter((n) => !n.online && deployed(n)).length
  const never = nodes.length - online.length - offline
  const sum = (pick: (n: Node) => number) => nodes.reduce((total, n) => total + pick(n), 0)

  // The busiest node rather than the average: skips NAT nodes whose shared
  // host CPU readings dominate the slot, falling back if every online node is NAT.
  const { node: busiest, skippedNat } = pickBusiest(nodes)
  const cpu = busiest?.metrics?.cpu ?? 0
  // Computed for the currently visible `nodes` slice so group filters reflect
  // only the filtered servers' live throughput and sparkline.
  const speedSeries = speedSeriesFor(nodes)
  const now = speedSeries.at(-1) ?? { rx: 0, tx: 0 }

  return (
    <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
      <Tile icon={Server} label="服务器">
        <div className="tnum mt-1 text-xl font-semibold">
          {online.length} / {nodes.length}
        </div>
        <div className="mt-auto pt-1 text-xs text-muted-foreground">
          {offline > 0 || never > 0 ? (
            <>
              {offline > 0 && (
                onToggleOffline ? (
                  <button
                    type="button"
                    onClick={onToggleOffline}
                    title={offlineOnly ? "点击取消仅看离线" : "点击仅看离线服务器"}
                    className={cn(
                      "cursor-pointer text-destructive hover:underline",
                      offlineOnly && "font-medium underline",
                    )}
                  >
                    {offline} 个离线
                  </button>
                ) : (
                  <span>{offline} 个离线</span>
                )
              )}
              {offline > 0 && never > 0 && "、"}
              {never > 0 && <span>{never} 个未接入</span>}
            </>
          ) : (
            nodes.length ? "全部在线" : "尚无节点"
          )}
        </div>
      </Tile>

      <Tile
        icon={Activity}
        label="最忙服务器 · 按 CPU"
        title={skippedNat ? "按当前 CPU 占用最高的在线服务器选出（已跳过 NAT 机器）" : "按当前 CPU 占用最高的在线服务器选出"}
      >
        <div className="tnum mt-1 text-xl font-semibold">{busiest ? `${cpu.toFixed(1)}%` : "—"}</div>
        {busiest && onOpenNode ? (
          <button
            type="button"
            onClick={() => onOpenNode(busiest.id)}
            title={`查看「${busiest.name}」详情`}
            className={cn(
              "mt-auto block max-w-full cursor-pointer truncate pt-1 text-left text-xs hover:underline",
              cpu >= 85 ? "font-medium text-foreground" : "text-muted-foreground hover:text-foreground",
            )}
          >
            {busiest.name}
          </button>
        ) : (
          <div className={cn("mt-auto truncate pt-1 text-xs", cpu >= 85 ? "font-medium text-foreground" : "text-muted-foreground")}>
            {busiest ? busiest.name : "无在线服务器"}
          </div>
        )}
      </Tile>

      <Tile icon={ArrowDownUp} label={"今日流量 · " + (offset ? "UTC" + offset : "Hub 时区")}>
        <Flow
          down={bytes(sum((n) => n.day_rx))}
          up={bytes(sum((n) => n.day_tx))}
          className="mt-1 text-sm font-semibold"
        />
        <div className="mt-2 text-xs text-muted-foreground">总流量</div>
        <Flow down={bytes(sum((n) => n.total_rx))} up={bytes(sum((n) => n.total_tx))} className="mt-0.5 text-sm" />
      </Tile>

      <Tile icon={Gauge} label="实时网速">
        <Flow down={rate(now.rx)} up={rate(now.tx)} className="mt-1 text-sm font-semibold" />
        <div className="mt-auto pt-1">
          <Spark
            series={[
              { values: speedSeries.map((s) => s.rx), className: "text-foreground" },
              { values: speedSeries.map((s) => s.tx), className: "text-muted-foreground" },
            ]}
          />
          <div className="mt-0.5 flex items-center gap-3 text-[10px] text-muted-foreground">
            <span className="inline-flex items-center gap-1">
              <span className="inline-block h-0.5 w-2.5 bg-foreground" aria-hidden />
              下行
            </span>
            <span className="inline-flex items-center gap-1">
              <span className="inline-block h-0.5 w-2.5 bg-muted-foreground" aria-hidden />
              上行
            </span>
          </div>
        </div>
      </Tile>
    </div>
  )
}
