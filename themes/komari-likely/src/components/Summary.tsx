import { useEffect, useState } from "react"
import { Activity, ArrowDown, ArrowDownUp, ArrowUp, Clock, Coins, Gauge, Server } from "lucide-react"

import { deployed } from "@/components/NodeCard"
import { Card } from "@/components/ui/card"
import { speedSeriesFor, type Node } from "@/lib/api"
import { pickBusiest } from "@/lib/filter"
import { bytes, percent, rate } from "@/lib/format"
import { cnyPer, summarizeCost, useCnyTable } from "@/lib/fx"
import { cn } from "@/lib/utils"

function Tile({ icon: Icon, label, title, className, children }: {
  icon: typeof Server; label: string; title?: string; className?: string; children: React.ReactNode
}) {
  return (
    <Card className={cn("gap-0 p-3", className)} title={title}>
      <div className="flex items-center gap-1.5 text-xs text-muted-foreground">
        <Icon className="size-3.5 shrink-0" />
        <span className="truncate">{label}</span>
      </div>
      {children}
    </Card>
  )
}

function localTimezone(): string {
  const mins = -new Date().getTimezoneOffset()
  const sign = mins >= 0 ? "+" : "-"
  const h = Math.floor(Math.abs(mins) / 60)
  const m = Math.abs(mins) % 60
  return `UTC${sign}${h}${m ? `:${String(m).padStart(2, "0")}` : ""}`
}

/** The clock komari's summary opens with, ticking once a second. */
function ClockFace() {
  const [now, setNow] = useState(() => new Date())
  useEffect(() => {
    const timer = setInterval(() => setNow(new Date()), 1000)
    return () => clearInterval(timer)
  }, [])
  return <div className="tnum mt-1 text-xl font-semibold">{now.toLocaleString("zh-CN", { hour12: false })}</div>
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

export function Summary({ offset, nodes, showCost, showBusiest = true, offlineOnly = false, onToggleOffline, onOpenNode }: {
  offset?: string; nodes: Node[]
  showCost?: boolean
  showBusiest?: boolean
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

  // The fleet's running bill, for the operator's eyes only: active recurring
  // cycles spread over their own days and converted at the day's table, plus
  // remaining value. Already-expired and one-time servers contribute zero daily
  // cost so the two numbers stay consistent.
  const table = useCnyTable(showCost && nodes.some((n) => !n.billing_hidden && n.price > 0 && n.currency !== "CNY"))
  const rates = table ?? { date: "", fetchedAt: 0, usd: {} }
  const cost = summarizeCost(nodes, rates)
  const omitted = [...new Set(nodes.filter((n) => n.price > 0 && n.billing_cycle !== "once"
    && n.currency !== "CNY" && cnyPer(n.currency, rates) === null).map((n) => n.currency))]

  // The busiest node rather than the average: skips NAT nodes whose shared
  // host CPU readings dominate the slot, falling back if every online node is NAT.
  const { node: busiest, skippedNat } = pickBusiest(nodes)
  const cpu = busiest?.metrics?.cpu ?? 0
  // Computed for the currently visible `nodes` slice so group/region filters
  // reflect only the filtered servers' throughput and sparkline.
  const speedSeries = speedSeriesFor(nodes)
  const now = speedSeries.at(-1) ?? { rx: 0, tx: 0 }

  return (
    // One desktop column per tile still on the page, so a fleet whose operator
    // hid the money or the busiest machine still fills its row edge to edge.
    <div
      className={cn(
        "grid grid-cols-2 gap-3",
        showBusiest && showCost ? "lg:grid-cols-6" : showBusiest || showCost ? "lg:grid-cols-5" : "lg:grid-cols-4",
      )}
    >
      {/* Full width on a phone: the row it opens would otherwise pair a clock
          with half a grid and leave the last tile alone below. */}
      <Tile icon={Clock} label={`当前时间 · ${localTimezone()}`} title="浏览器本地时间" className="col-span-2 lg:col-span-1">
        <ClockFace />
      </Tile>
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
                      "cursor-pointer text-red-700 hover:underline dark:text-red-400",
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

      {showBusiest && (
        <Tile
          icon={Activity}
          label="最忙服务器 · 按 CPU"
          title={skippedNat ? "按当前 CPU 占用最高的在线服务器选出（已跳过 NAT 机器）" : "按当前 CPU 占用最高的在线服务器选出"}
        >
          {/* What "busiest" meant, spread two to a row like the traffic tile --
              the two boards, then the disk and the wire (down and up summed) --
              then who it was. */}
          {busiest?.metrics ? (
            <div className="tnum mt-1 grid grid-cols-2 gap-x-2 gap-y-1 text-xs">
              <span>CPU {busiest.metrics.cpu.toFixed(0)}%</span>
              <span>内存 {percent(busiest.metrics.mem_used, busiest.mem_total).toFixed(0)}%</span>
              <span>磁盘 {percent(busiest.metrics.disk_used, busiest.disk_total).toFixed(0)}%</span>
              <span className="col-span-2 inline-flex items-center gap-0.5 sm:col-span-1" title="上下行总网速">
                  <ArrowUp className="size-3 shrink-0 text-muted-foreground" />
                  <ArrowDown className="size-3 shrink-0 text-muted-foreground" />
                  {rate(busiest.metrics.net_rx + busiest.metrics.net_tx).replace(" ", "")}
                </span>
            </div>
          ) : (
            <div className="mt-1 text-xs text-muted-foreground">无在线服务器</div>
          )}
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
              {busiest?.name ?? "—"}
            </div>
          )}
        </Tile>
      )}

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

      {/* The money tile follows the operator's call: signed-in always, the
          public page only when they chose to share it. */}
      {showCost && (
        <Tile icon={Coins} label="每日成本" className="col-span-2 lg:col-span-1">
          <div className="tnum mt-1 text-xl font-semibold">
            {cost.known === 0
              ? table === undefined ? "…" : "—"
              : `${cost.approx ? "≈¥" : "¥"}${cost.daily.toFixed(2)}`}
          </div>
          {omitted.length > 0 && <p className="break-words text-xs text-muted-foreground">未计入（缺汇率）· {omitted.join("、")}</p>}
          {cost.known > 0 && (
            <div className="tnum mt-auto pt-1 text-xs">
              总价值 {cost.approx ? "≈" : ""}¥{cost.value.toFixed(2)}
            </div>
          )}
        </Tile>
      )}
    </div>
  )
}
