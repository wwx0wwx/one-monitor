import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react"
import { ArrowLeft } from "lucide-react"
import {
  Area, AreaChart, Brush, CartesianGrid, ComposedChart, Line, LineChart, ResponsiveContainer,
  Tooltip, XAxis, YAxis,
} from "recharts"

import { Skeleton } from "@/components/ui/skeleton"
import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { deployed, Status, Tags, Uptime } from "@/components/NodeCard"
import { Flag } from "@/components/Flag"
import { api, type Node } from "@/lib/api"
import { useCnyRate } from "@/lib/fx"
import { CHART_REFRESH_MS, nextRefreshWait } from "@/lib/refresh"
import {
  axisBytes, axisTop, bytes, clockFor, CYCLE_DAYS, daysUntil, pair, quarters, cpuName, CYCLES, FOREVER, money, osName, rate, timeTicks,
} from "@/lib/format"

import { mean, percentage, withGaps, type Totals } from "@/lib/history"

type HistoryData = { metrics: Point[]; ping: PingPoint[]; probes: Probes; loss?: Loss; step?: number; stats?: Record<string, Totals>; received?: string }
type Point = {
  ts: number
  cpu: number
  mem_used: number
  disk_used: number
  net_rx: number
  net_tx: number
}
// `latency` is the bucket's median round trip, null when every probe in it timed
// out. `band` is the range its answers spanned, absent when they spanned nothing.
// `loss` is the percentage that timed out, absent when none did.
type PingPoint = {
  task_id: number
  ts: number
  latency: number | null
  band?: [number, number]
  loss?: number
}
/** Probe names by id, sent alongside the samples they label. */
type Probes = Record<string, string>
/**
 * Proportion of the whole window each probe lost, by id, absent for probes that
 * lost nothing. Sent because it cannot be derived here: every bucket's `loss` is
 * already a percentage of that bucket, so the sample counts it was divided by are
 * unavailable. Averaging them would weight a bucket holding one sample equally
 * with one holding twelve, and the window's first and last buckets are partial
 * regardless of what the probe does.
 */
type Loss = Record<string, number>

const RANGES = [
  { hours: 1, label: "1 小时" },
  { hours: 6, label: "6 小时" },
  { hours: 24, label: "24 小时" },
  { hours: 168, label: "7 天" },
]

// Both tabs share the same range ladder and labels so switching between
// resources and latency never surprises the reader with mismatched steps.
const RANGES_FOR = {
  resources: RANGES,
  latency: RANGES,
}

const AXIS = { stroke: "currentColor", fontSize: 11, tickLine: false, axisLine: false }

const TOOLTIP_STYLE = {
  fontSize: 12,
  backgroundColor: "var(--popover)",
  borderColor: "var(--border)",
  color: "var(--popover-foreground)",
  borderRadius: "8px",
}

const TOOLTIP_LABEL_STYLE = { color: "var(--popover-foreground)" }

// No grow-in animation: it would spend 1.5 s drawing a line across the panel on
// every range change, on a page meant to be read at a glance, and on the latency
// chart across seven hundred points per probe.
const SERIES = { dot: false as const, strokeWidth: 1.5, isAnimationActive: false }

// One width for every stacked panel's value axis. Sized to their own labels --
// 40px under "100%", 68px under "172 MB" -- the four plot areas would be offset by
// 28px, placing a CPU spike and the network spike that caused it at different x.
const Y_WIDTH = 68

// Six probes need six colours, not shades of one: lightness alone runs out at
// three lines, and the dash patterns this chart once leaned on read as texture
// once every ping in the window is drawn. Mid-brightness hues, readable on the
// light card and the dark one alike.
const PALETTE = [
  "#3b82f6", "#22c55e", "#f97316", "#8b5cf6", "#ef4444", "#06b6d4", "#ec4899", "#eab308",
]

const TABS = [
  { key: "resources", label: "资源" },
  { key: "latency", label: "网络延迟" },
] as const

/** One chart as a card, the shape every panel on this page takes. */
function Panel({ title, legend, children }: { title: string; legend?: React.ReactNode; children: React.ReactNode }) {
  return (
    <Card className="gap-0 p-4">
      <div className="mb-2 flex items-center justify-between gap-2">
        <h4 className="text-xs font-medium text-muted-foreground">{title}</h4>
        {legend}
      </div>
      <div className="h-48 w-full text-muted-foreground">{children}</div>
    </Card>
  )
}

// `tab` marks the two view tabs (资源 / 网络延迟) rather than the range and
// toggle chips that borrow the same look: only they are tabs of a tablist, so
// only they take the tab role and its selected state.
function Tab({ active, onClick, children, tab, title }: {
  active: boolean; onClick: () => void; children: string; tab?: boolean; title?: string
}) {
  return (
    <button
      onClick={onClick}
      role={tab ? "tab" : undefined}
      aria-selected={tab ? active : undefined}
      title={title}
      className={`frost-chip rounded-md px-2.5 py-1 text-xs transition-colors ${
        active ? "bg-primary text-primary-foreground" : "text-muted-foreground hover:bg-muted"
      }`}
    >
      {children}
    </button>
  )
}

/**
 * A centred moving average over what answered, `window` buckets wide. Averaging
 * the neighbours rather than passing through is what turns jitter into a
 * readable trend; nulls stay null, so a timeout remains a gap and not a flat
 * line drawn across it.
 */
function smoothSeries(points: PingPoint[], window = 5): (number | null)[] {
  const half = window >> 1
  return points.map((p, i) => {
    if (p.latency === null) return null
    const near = points
      .slice(Math.max(0, i - half), i + half + 1)
      .flatMap((x) => (x.latency === null ? [] : [x.latency]))
    return near.length ? near.reduce((a, b) => a + b, 0) / near.length : p.latency
  })
}

function Fact({ label, value, title }: { label: string; value?: string | number | null; title?: string }) {
  if (value === null || value === undefined || value === "") return null
  return (
    <div className="min-w-0">
      <dt className="text-xs text-muted-foreground">{label}</dt>
      <dd className="truncate text-sm" title={title}>{value}</dd>
    </div>
  )
}

/** What the machine has cost but not yet consumed: price spread over its
 *  billing cycle, times the days left on it, converted at the day's published
 *  rate. `fx` is CNY per unit of the node's currency; `undefined` means the
 *  table is still on its way, `null` that no source answered -- in which case
 *  the price shows in its own currency rather than an invented rate pretending
 *  to be today's. */
function remainingValue(node: Node, fx: number | null | undefined): string {
  if (node.price <= 0) return "免费"
  if (node.billing_cycle === "once") return "一次性"
  const days = daysUntil(node.expires_at)
  if (days === null) return FOREVER
  // An unknown cycle names no span to decay over.
  const span = CYCLE_DAYS[node.billing_cycle]
  if (!span) return "—"
  const native = Math.max(0, node.price * (days / span))
  if (node.currency === "CNY") return `¥${native.toFixed(2)}`
  if (fx === undefined) return "…"
  if (fx === null) return money(native, node.currency)
  return `≈ ¥${(native * fx).toFixed(2)}`
}

export function NodeDetail({ node, onBack }: { node: Node; onBack: () => void }) {
  const fx = useCnyRate(node.billing_hidden ? undefined : node.currency)
  const [tab, setTab] = useState<(typeof TABS)[number]["key"]>("resources")
  // Each tab keeps its own range: a 7-day trend and a 1-hour trace answer
  // different questions.
  const [ranges, setRanges] = useState({ resources: 6, latency: 6 })
  const hours = ranges[tab]
  const [smooth, setSmooth] = useState(false)
  // Probes switched off. Hiding a slow one is what makes the fast ones readable,
  // as the axis rescales to what remains.
  const [hiddenProbes, setHiddenProbes] = useState<number[]>([])
  // Whether a timeout reads as a gap in the line (off) or is bridged over (on),
  // the two ways a lossy probe can honestly be drawn.
  const [connect, setConnect] = useState(true)
  const [data, setData] = useState<HistoryData | null>(null)
  // Retained rather than folded into an empty result: a refused request and an
  // empty window are different answers, and the hub has reason to refuse this one
  // -- it caps how many history windows it builds concurrently, since each holds
  // the connection the agents report through. Rendered as an empty window, a 503
  // would misdirect the reader.
  const [stale, setStale] = useState(false)
  const [failed, setFailed] = useState("")
  // Where the brush has been dragged, so the axis reticks for the visible span
  // rather than retaining the whole window's ticks.
  const [zoom, setZoom] = useState<[number, number] | null>(null)
  // Where the latency chart card begins on screen, measured via layout effect
  // rather than an inline ref callback so 2s live updates never force reflow.
  const chartCardRef = useRef<HTMLDivElement>(null)
  const [chartTop, setChartTop] = useState(0)

  // Single coordinated effect owns both the initial load and the 10-second
  // background refresh, sharing `inFlight` so visibility changes cannot trigger
  // duplicate concurrent fetches for the same window.
  useEffect(() => {
    let active = true
    let inFlight = false
    let wait = CHART_REFRESH_MS
    let timer: ReturnType<typeof setTimeout> | undefined
    // oxlint-disable-next-line react/set-state-in-effect
    setData(null)
    // oxlint-disable-next-line react/set-state-in-effect
    setZoom(null)
    // oxlint-disable-next-line react/set-state-in-effect
    setFailed("")

    const points = Math.round(globalThis.innerWidth * (globalThis.devicePixelRatio || 1))
    const series = tab === "latency" ? "ping" : "metrics"
    const path = `/nodes/${node.id}/metrics?hours=${hours}&points=${points}&series=${series}`

    const fetchWindow = (initial: boolean) => {
      clearTimeout(timer)
      if (!active || inFlight || (!initial && document.visibilityState === "hidden")) return
      inFlight = true
      api<HistoryData>(path)
        .then((next) => {
          if (!active) return
          setData({ ...next, received: new Date().toLocaleString() })
          setStale(false)
          setFailed("")
          wait = nextRefreshWait(wait, true)
        })
        .catch((e: Error) => {
          if (!active) return
          if (!initial) setStale(true)
          if (initial) {
            setFailed(e.message || "网络错误")
            setData({ metrics: [], ping: [], probes: {} })
          }
          wait = nextRefreshWait(wait, false)
        })
        .finally(() => {
          inFlight = false
          if (active) timer = setTimeout(() => fetchWindow(false), wait)
        })
    }

    fetchWindow(true)
    const onVisible = () => { if (document.visibilityState === "visible") fetchWindow(false) }
    document.addEventListener("visibilitychange", onVisible)
    return () => {
      active = false
      clearTimeout(timer)
      document.removeEventListener("visibilitychange", onVisible)
    }
  }, [node.id, hours, tab])

  const m = node.metrics
  // One series per probe that reported, labelled from the names the samples
  // arrived with. Memoised, as are the two below: the node prop changes every few
  // seconds as live metrics arrive, and rebuilding the chart's data array on those
  // renders would reset the brush.
  const pingSeries = useMemo(
    () =>
      [...new Set((data?.ping ?? []).map((p) => p.task_id))]
        .map((id) => {
          // Timeouts are retained: dropping them would draw a probe losing half
          // its packets as an unbroken line, and one that never answered not at
          // all.
          const points = (data?.ping ?? []).filter((p) => p.task_id === id)
          const avg = mean(data?.stats?.[id])
          // Taken from the hub rather than summed from the buckets above, each of
          // which is already a percentage of its own bucket, so averaging them
          // would report one lost round in thirteen as 50%. Left unrounded, since
          // `Math.round` would render 0.28% and 0.00% as the same badge, and the
          // absence of a badge denotes no loss.
          const loss = data?.loss?.[id] ?? 0
          return { id, name: data?.probes?.[id] ?? `探测 ${id}`, points, loss, avg }
        })
        .filter((s) => s.points.length > 0),
    [data],
  )

  // Answered samples only: a bucket whose every probe timed out draws a gap,
  // not a point a reader can use, so "how much is there" counts what answered.
  const answeredPings = pingSeries.reduce((n, s) => n + s.points.filter((p) => p.latency !== null).length, 0)
  // The whole window's sample count, timeouts included. 100% loss is not "no
  // data": the buckets hold real probe records whose every answer timed out,
  // which is evidence about the target -- unreachable, or the path drops
  // everything -- and deserves its own message rather than being folded into
  // the emptier cases below.
  const totalPings = pingSeries.reduce((n, s) => n + s.points.length, 0)

  // The hub answers in seconds; the time axis requires milliseconds.
  const metricRows = useMemo(
    () => withGaps(data?.metrics ?? [], data?.step),
    [data],
  )

  // Axis tops for the two panels with no capacity to measure against. CPU and a
  // transfer rate do not express fullness: against a fixed 0-100, a machine
  // sitting at 0.4% draws as a line along the panel's floor. Memory and disk keep
  // their totals as tops, where fullness is the entire question.
  const tops = useMemo(() => {
    const max = (pick: (m: Point) => number) =>
      (data?.metrics ?? []).reduce((hi, m) => Math.max(hi, pick(m)), 0)
    return {
      // A floor of 4%, or a machine that never exceeds 0.4% would get an axis of
      // 0-0.4 and render every scheduler blip as a peak. Capped at 100.
      cpu: axisTop(max((m) => m.cpu), 4, 10, 100),
      // Base 1024, so the steps are round in the unit `axisBytes` prints.
      rate: axisTop(max((m) => Math.max(m.net_rx, m.net_tx)), 1024, 1024),
    }
  }, [data])

  const shownProbes = useMemo(
    () => pingSeries.filter((s) => !hiddenProbes.includes(s.id)),
    [pingSeries, hiddenProbes],
  )
  // Keyed on the full list, so a line keeps its colour when others are hidden.
  const probeColor = (id: number) => PALETTE[pingSeries.findIndex((p) => p.id === id) % PALETTE.length]

  // The hub stamps every sample with its bucket rather than the second the probe
  // finished, so probes reporting at the bucket's rate share rows instead of each
  // contributing its own: a day of four probes is 717 rows rather than 2,868. A
  // slower probe leaves gaps in its own column, which is what `connectNulls`
  // addresses.
  //
  // Every probe and both versions of every sample are held here whether or not
  // they are on screen: recharts resets the brush when the data array changes
  // identity, and re-reads a controlled selection only when the index props
  // change, which they do not. Hiding a probe or enabling smoothing therefore
  // selects a `dataKey` rather than rebuilding the array.
  const pingRows = useMemo(() => {
    const rows = new Map<
      number,
      { ts: number } & Record<string, number | [number, number] | null>
    >()
    for (const s of pingSeries) {
      const smoothed = smoothSeries(s.points)
      s.points.forEach((p, i) => {
        const row = rows.get(p.ts) ?? { ts: p.ts * 1_000 }
        row[`t${s.id}`] = p.latency
        row[`s${s.id}`] = smoothed[i]
        row[`l${s.id}`] = p.loss ?? 0
        // Raw even when the line draws the moving average: the band exists to
        // show the spread such averaging smooths over, and averaging it in
        // turn would hide the very points it carries.
        row[`b${s.id}`] = p.band ?? null
        rows.set(p.ts, row)
      })
    }
    return [...rows.values()].sort((a, b) => a.ts - b.ts)
  }, [pingSeries])

  // A real time axis rather than the category axis recharts defaults to: on a
  // category axis ticks are selected by index, so a period the agent was offline
  // for collapses to nothing.
  const timeAxis = (rows: { ts: number }[], from = 0, to = rows.length - 1) => ({
    dataKey: "ts",
    type: "number" as const,
    domain: ["dataMin", "dataMax"] as const,
    // Explicit, or recharts places them at 05:14 and 10:22. Any that still collide
    // are dropped by `minTickGap`.
    ticks: rows.length ? timeTicks(rows[from].ts, rows[to].ts) : undefined,
    tickFormatter: clockFor(hours),
    minTickGap: hours > 24 ? 72 : 40,
    ...AXIS,
  })

  const showLatencyChart = Boolean(data && !failed && tab === "latency" && pingSeries.length > 0 && answeredPings >= 2)
  useLayoutEffect(() => {
    if (!showLatencyChart) return
    const measure = () => {
      const el = chartCardRef.current
      if (!el) return
      const next = Math.round(el.getBoundingClientRect().top + scrollY)
      setChartTop((prev) => (prev === next ? prev : next))
    }
    measure()
    addEventListener("resize", measure)
    return () => removeEventListener("resize", measure)
  }, [showLatencyChart, node.id])

  // What the CNY figure stands on, for the hover: the day the table was
  // published and the rate it quoted.
  const fxNote = node.currency !== "CNY" && typeof fx.rate === "number"
    ? `按汇率自动折算为人民币（${fx.date || "最近"} · 1 ${node.currency} = ${fx.rate.toFixed(4)} CNY）`
    : undefined
  const attached = deployed(node)
  const brushFrom = zoom ? Math.min(zoom[0], Math.max(0, pingRows.length - 1)) : 0
  const brushTo = zoom ? Math.min(zoom[1], Math.max(0, pingRows.length - 1)) : Math.max(0, pingRows.length - 1)
  const probeStatsEntries = Object.entries(data?.stats ?? {})

  return (
    <div className="space-y-4">
      {/* The machine's whole spec sheet in one card. */}
      <Card className="gap-4 p-4">
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1.5">
          {/* The way back for a touch screen and a mouse alike: Esc already
              leaves, but nothing on the page says so. The site name in the
              header returns too, for readers who look there first. */}
          <Button variant="ghost" size="icon" onClick={onBack} title="返回 (Esc)" aria-label="返回" className="-ml-2 shrink-0">
            <ArrowLeft />
          </Button>
          <Flag country={node.country} />
          <h2 className="min-w-0 text-lg font-medium break-words">{node.name}</h2>
          <div className="flex shrink-0 items-center gap-2">
            <Status node={node} />
            <Uptime node={node} />
          </div>
        </div>

        {/* The operator's semicolon badges, one row under the name -- the same
            blocks the card carries. Public by design, unlike the note below,
            which only a signed-in panel ever receives. */}
        <Tags node={node} className="" />

        {!attached && (
          <p className="text-sm text-muted-foreground">
            该节点尚未接入，等待 Agent 首次上报硬件规格与监控数据。
          </p>
        )}

        {/* One flat row of facts: hardware specs appear only once the agent has
            reported at least once, avoiding bogus 0 核 / 0 B entries. */}
        <dl className="grid gap-x-6 gap-y-3 md:grid-cols-2 lg:grid-cols-3">
          {attached && (
            <>
              <Fact label="系统" value={[osName(node.os), node.kernel].filter(Boolean).join(" · ")} />
              <Fact
                label="架构"
                value={[node.arch, node.virt !== "none" ? node.virt : "", m ? `${m.procs} 进程` : ""]
                  .filter(Boolean)
                  .join(" · ")}
              />
              <Fact
                label="CPU"
                value={node.cpu_name ? `${cpuName(node.cpu_name)} × ${node.cpu_cores}` : `${node.cpu_cores} 核`}
              />
              <Fact label="RAM" value={bytes(node.mem_total)} />
              {/* A machine without swap is stating a fact about itself, worth the row. */}
              <Fact
                label="SWAP"
                value={node.swap_total > 0
                  ? m
                    ? pair(m.swap_used, node.swap_total)
                    : bytes(node.swap_total)
                  : "未启用"}
              />
              <Fact label="硬盘" value={bytes(node.disk_total)} />
              <Fact label="今日流量" value={`↓ ${bytes(node.day_rx)} · ↑ ${bytes(node.day_tx)}`} />
              <Fact label="总流量" value={`↓ ${bytes(node.total_rx)} · ↑ ${bytes(node.total_tx)}`} />
            </>
          )}
          <Fact label="最近上报" value={node.last_seen ? new Date(node.last_seen * 1000).toLocaleString() : "尚未接入"} />
          {!node.billing_hidden && <>
          <Fact
            label="价格"
            value={node.price > 0
              ? `${money(node.price, node.currency)} / ${CYCLES[node.billing_cycle] ?? node.billing_cycle}`
              : "免费"}
          />
          <Fact label="剩余价值" value={remainingValue(node, fx.rate)} title={fxNote} />
          <Fact label="到期时间" value={node.billing_cycle === "once" ? "一次性（无到期日）" : (node.expires_at ?? FOREVER)} />
          </>}
        </dl>

        {node.remark && (
          // break-all: remarks are free text, and the long unbroken kind is
          // usually a URL -- whitespace-pre-wrap guards only the spaces it
          // still has, so without this the card grows a sideways scrollbar.
          <p className="rounded-md bg-muted px-3 py-2 text-sm break-all whitespace-pre-wrap">{node.remark}</p>
        )}
      </Card>

      <div className="space-y-2 border-t pt-4">
        <div className="flex gap-1" role="tablist" aria-label="数据视图">
          {TABS.map((t) => (
            <Tab key={t.key} active={tab === t.key} onClick={() => setTab(t.key)} tab>
              {t.label}
            </Tab>
          ))}
        </div>
        <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
          <div className="flex gap-1">
            {RANGES_FOR[tab].map((r) => (
              <Tab
                key={r.hours}
                active={hours === r.hours}
                onClick={() => setRanges((all) => ({ ...all, [tab]: r.hours }))}
              >
                {r.label}
              </Tab>
            ))}
          </div>
          {tab === "latency" && (
            <>
              <Tab active={smooth} onClick={() => setSmooth((s) => !s)} title="对延迟曲线做 5 点移动平均，过滤瞬时抖动">
                平滑
              </Tab>
              <Tab active={connect} onClick={() => setConnect((c) => !c)} title="开启时跨过失败/超时空缺连线；关闭后在超时位置留出断口">
                连接断点
              </Tab>
            </>
          )}
        </div>
      </div>

      {data?.received && <p className={stale ? "text-sm text-destructive" : "text-xs text-muted-foreground"} role="status">
        {stale && "刷新失败，正在显示旧数据 · "}历史更新于 {data.received}
      </p>}
      {tab === "latency" && data && !failed && (
        <p className="text-xs text-muted-foreground">
          近 {hours} 小时 · TCP 建连耗时 · 成功样本均值与实测失败占比。平滑和连接断点只改变绘图，轮次仅含已上报记录。
        </p>
      )}
      {!data ? (
        <Skeleton className="h-40 w-full" />
      ) : failed ? (
        <p className="py-8 text-center text-sm text-destructive" role="alert">读取历史数据失败：{failed}</p>
      ) : tab === "latency" ? (
        <div className="space-y-3">
          {pingSeries.length === 0 ? (
            <p className="py-8 text-center text-sm text-muted-foreground">{probeStatsEntries.length ? "本窗口均为跳过，暂无实测结果" : "这段时间没有延迟数据"}</p>
          ) : totalPings > 0 && answeredPings === 0 ? (
            // Every bucket recorded, every probe timed out: not an empty window
            // nor a young one, but a verdict -- the target is unreachable or the
            // path loses 100%. Drawing nothing is correct; saying nothing would
            // misreport it as 数据积累中.
            <p className="py-8 text-center text-sm text-muted-foreground">实测 TCP 连接全部失败，请检查目标端口和网络</p>
          ) : answeredPings < 2 ? (
            // One answered sample draws nothing -- dot:false leaves a lone point
            // invisible -- and an empty panel reads as broken. A window this
            // fresh is usually a machine just added; say so instead.
            <p className="py-8 text-center text-sm text-muted-foreground">数据积累中，稍后再看</p>
          ) : (
            // An explicit pixel height on the card, so the chart can be `flex-1`
            // within it while the legend takes what it needs: four probes are one
            // row of chips on a desktop and two on a phone, so any fixed
            // reservation is wrong on one of them. The card is the same frosted
            // surface the resource panels wear, so the lines read over a
            // background picture too; the extra rem over the old bare column
            // pays for the card's own bottom padding.
            <Card
              ref={chartCardRef}
              style={
                chartTop
                  ? { height: `calc(100svh - ${chartTop}px - 2rem)` }
                  : undefined
              }
              className="min-h-72 gap-3 p-4">
              {/* `min-h-0` is what makes `flex-1` a real number rather than the
                  content's own height: ResponsiveContainer reads its parent, and
                  a flex child not told it may shrink reports whatever the SVG
                  last was. The column above has a height in pixels, so this
                  resolves at layout instead of coming back 0. */}
              <div className="min-h-0 w-full flex-1 text-muted-foreground">
                {shownProbes.length === 0 ? (
                  <p className="py-8 text-center text-sm">没有选中任何探测</p>
                ) : (
                  <ResponsiveContainer>
                    <ComposedChart data={pingRows}>
                      <CartesianGrid strokeDasharray="3 3" className="stroke-border" vertical={false} />
                      <XAxis {...timeAxis(pingRows, brushFrom, brushTo)} />
                      {/* Not anchored at zero: these lines live in a narrow band
                          far from it, and zero flattens every wobble. */}
                      <YAxis unit="ms" width={52} domain={["auto", "auto"]} {...AXIS} />
                      <Tooltip
                        labelFormatter={(ts) => new Date(Number(ts)).toLocaleString("zh-CN")}
                        // The line is drawn from what answered, so without this a
                        // bucket that lost most of its packets reads as normal.
                        // `dataKey` is `t7`/`s7`; the loss sits at `l7`.
                        formatter={(v, name, item) => {
                          const loss = Number(item?.payload?.[`l${String(item.dataKey).slice(1)}`] ?? 0)
                          return [`${Number(v).toFixed(1)} ms${loss > 0 ? ` · 失败 ${loss}%` : ""}`, name]
                        }}
                        contentStyle={TOOLTIP_STYLE}
                        labelStyle={TOOLTIP_LABEL_STYLE}
                      />
                      {/* Behind the line, the range that bucket's answers
                          spanned -- Smokeping's "smoke". At the day window a
                          bucket moves 63 ms at the 90th percentile against the
                          25 ms the trend moves, so a line alone draws the smaller
                          of the two.

                          Only with one probe on screen: rendered for four, the
                          bands overlap into a fog and their extremes drag the
                          axis from 165-385 out to 140-420. */}
                      {shownProbes.length === 1 &&
                        shownProbes.map((s) => (
                          <Area
                            key={`band${s.id}`}
                            dataKey={`b${s.id}`}
                            stroke="none"
                            fill={probeColor(s.id)}
                            fillOpacity={0.16}
                            isAnimationActive={false}
                            tooltipType="none"
                            legendType="none"
                            connectNulls
                          />
                        ))}
                      {shownProbes.map((s) => (
                        <Line
                          key={s.id}
                          dataKey={`${smooth ? "s" : "t"}${s.id}`}
                          name={s.name}
                          stroke={probeColor(s.id)}
                          {...SERIES}
                          connectNulls={connect}
                        />
                      ))}
                      {/* Drag either handle to zoom into a stretch of the trend. */}
                      <Brush
                        dataKey="ts"
                        height={22}
                        travellerWidth={8}
                        startIndex={brushFrom}
                        endIndex={brushTo}
                        tickFormatter={clockFor(hours)}
                        className="fill-muted"
                        stroke="var(--color-muted-foreground)"
                        onChange={(r) => setZoom([r.startIndex ?? 0, r.endIndex ?? pingRows.length - 1])}
                      />
                    </ComposedChart>
                  </ResponsiveContainer>
                )}
              </div>

              {/* Under the chart: what it covers is picked at the top, what is
                  drawn in it is picked here. Recharts paints the brush into the
                  same SVG as the axis, so this is as close beneath as HTML
                  sits. Every probe carries its label -- the mean of what it
                  answered and the share that never came back -- N/A standing in
                  for a probe the window never heard from. */}
              <div className="flex flex-wrap items-center justify-center gap-1.5">
                {pingSeries.map((s) => {
                  const shown = !hiddenProbes.includes(s.id)
                  return (
                    <button
                      key={s.id}
                      onClick={() =>
                        setHiddenProbes((h) => (shown ? [...h, s.id] : h.filter((id) => id !== s.id)))
                      }
                      className={`inline-flex items-center gap-1.5 rounded-md border px-2 py-1 text-xs transition-opacity ${
                        shown ? "" : "opacity-40"
                      }`}
                    >
                      {/* The swatch carries the same colour as the line. */}
                      <svg width="14" height="6" className="shrink-0" aria-hidden>
                        <line
                          x1="0"
                          y1="3"
                          x2="14"
                          y2="3"
                          stroke={probeColor(s.id)}
                          strokeWidth="2"
                        />
                      </svg>
                      {s.name}
                      <span className="tnum text-muted-foreground">
                        {s.avg === null ? "N/A" : `${s.avg.toFixed(1)} ms`} | {percentage(s.loss)}
                      </span>
                    </button>
                  )
                })}
              </div>
            </Card>
          )}
          {probeStatsEntries.length > 0 && (
            <details open={!showLatencyChart} className="rounded-lg border bg-card px-3.5 py-2.5 text-xs text-muted-foreground">
              <summary className="cursor-pointer select-none font-medium text-foreground">
                探测统计明细（{probeStatsEntries.length} 项）
              </summary>
              <div className="mt-2.5 overflow-x-auto">
                <table className="w-full text-left">
                  <thead>
                    <tr className="border-b text-[11px] text-muted-foreground">
                      <th className="pb-1.5 pr-3 font-medium">探测任务</th>
                      <th className="pb-1.5 pr-3 font-medium">均值</th>
                      <th className="pb-1.5 pr-3 font-medium">实测</th>
                      <th className="pb-1.5 pr-3 font-medium">失败（占比）</th>
                      <th className="pb-1.5 font-medium">跳过</th>
                    </tr>
                  </thead>
                  <tbody className="tnum divide-y">
                    {probeStatsEntries.map(([id, stats]) => {
                      const avg = mean(stats)
                      return (
                        <tr key={id}>
                          <td className="py-1.5 pr-3 font-medium text-foreground">{data.probes?.[id] ?? id}</td>
                          <td className="py-1.5 pr-3 whitespace-nowrap">{avg === null ? "—" : `${avg.toFixed(1)} ms`}</td>
                          <td className="py-1.5 pr-3 whitespace-nowrap">{stats.measured} 次</td>
                          <td className="py-1.5 pr-3 whitespace-nowrap">
                            {stats.failed} 次（{stats.measured ? percentage(100 * stats.failed / stats.measured) : "—"}）
                          </td>
                          <td className="py-1.5 whitespace-nowrap">{stats.skipped} 次</td>
                        </tr>
                      )
                    })}
                  </tbody>
                </table>
              </div>
            </details>
          )}
        </div>
      ) : data.metrics.length === 0 ? (
        <p className="py-8 text-center text-sm text-muted-foreground">这段时间没有历史数据</p>
      ) : data.metrics.length < 2 ? (
        // As on the latency tab: a single sample draws no line, and four blank
        // panels read as four broken charts rather than one machine too new
        // to have history.
        <p className="py-8 text-center text-sm text-muted-foreground">数据积累中，稍后再看</p>
      ) : (
        // Two across where the viewport allows: a half-width panel still holds
        // a day of minutes legibly, and the page stops being four full-width
        // stripes.
        <div className="grid gap-4 md:grid-cols-2">
          <Panel title="CPU">
            <ResponsiveContainer>
              <AreaChart data={metricRows}>
                <CartesianGrid strokeDasharray="3 3" className="stroke-border" vertical={false} />
                <XAxis {...timeAxis(metricRows)} />
                <YAxis domain={[0, tops.cpu]} ticks={quarters(tops.cpu)} unit="%" width={Y_WIDTH} {...AXIS} />
                <Tooltip
                  labelFormatter={(ts) => new Date(Number(ts)).toLocaleString("zh-CN")}
                  formatter={(v) => [`${Number(v).toFixed(1)}%`, "CPU"]}
                  contentStyle={TOOLTIP_STYLE}
                  labelStyle={TOOLTIP_LABEL_STYLE}
                />
                <Area dataKey="cpu" stroke="var(--color-chart-1)" fill="var(--color-chart-1)" fillOpacity={0.15} {...SERIES} connectNulls={false} />
              </AreaChart>
            </ResponsiveContainer>
          </Panel>

          {/* The axis top is the machine's memory, so the line's height is the
              fraction in use whatever range is picked. Tracking the window's
              own maximum, which is what an area chart does by default, puts
              127 MB of a 457 MB box at the top of the panel. The size is in the
              title because the axis top is claiming it. */}
          <Panel title={`内存 · ${bytes(node.mem_total)}`}>
            <ResponsiveContainer>
              <AreaChart data={metricRows}>
                <CartesianGrid strokeDasharray="3 3" className="stroke-border" vertical={false} />
                <XAxis {...timeAxis(metricRows)} />
                <YAxis domain={[0, node.mem_total]} ticks={quarters(node.mem_total)} tickFormatter={axisBytes} width={Y_WIDTH} {...AXIS} />
                <Tooltip
                  labelFormatter={(ts) => new Date(Number(ts)).toLocaleString("zh-CN")}
                  formatter={(v) => bytes(Number(v))}
                  contentStyle={TOOLTIP_STYLE}
                  labelStyle={TOOLTIP_LABEL_STYLE}
                />
                <Area dataKey="mem_used" name="内存" stroke="var(--color-chart-2)" fill="var(--color-chart-2)" fillOpacity={0.15} {...SERIES} connectNulls={false} />
              </AreaChart>
            </ResponsiveContainer>
          </Panel>

          {/* A rate has no total to be a fraction of, so this one climbs the
              ladder like CPU rather than pinning to a capacity. */}
          <Panel
            title="网络速率"
            legend={(
              <div className="flex items-center gap-3 text-[11px] text-muted-foreground">
                <span className="inline-flex items-center gap-1">
                  <span className="inline-block h-0.5 w-3 bg-[var(--color-ok)]" aria-hidden />
                  下行
                </span>
                <span className="inline-flex items-center gap-1">
                  <span className="inline-block h-0.5 w-3 bg-[var(--color-chart-1)]" aria-hidden />
                  上行
                </span>
              </div>
            )}
          >
            <ResponsiveContainer>
              <LineChart data={metricRows}>
                <CartesianGrid strokeDasharray="3 3" className="stroke-border" vertical={false} />
                <XAxis {...timeAxis(metricRows)} />
                <YAxis domain={[0, tops.rate]} ticks={quarters(tops.rate)} tickFormatter={axisBytes} unit="/s" width={Y_WIDTH} {...AXIS} />
                <Tooltip
                  labelFormatter={(ts) => new Date(Number(ts)).toLocaleString("zh-CN")}
                  formatter={(v) => rate(Number(v))}
                  contentStyle={TOOLTIP_STYLE}
                  labelStyle={TOOLTIP_LABEL_STYLE}
                />
                <Line dataKey="net_rx" name="下行" stroke="var(--color-ok)" {...SERIES} connectNulls={false} />
                <Line dataKey="net_tx" name="上行" stroke="var(--color-chart-1)" {...SERIES} connectNulls={false} />
              </LineChart>
            </ResponsiveContainer>
          </Panel>

          {/* The disk it is filling, for the same reason as memory: a node
              using 2.7% of its disk draws along the top of the panel when the
              axis tracks the window's own maximum. */}
          <Panel title={`硬盘 · ${bytes(node.disk_total)}`}>
            <ResponsiveContainer>
              <AreaChart data={metricRows}>
                <CartesianGrid strokeDasharray="3 3" className="stroke-border" vertical={false} />
                <XAxis {...timeAxis(metricRows)} />
                <YAxis domain={[0, node.disk_total]} ticks={quarters(node.disk_total)} tickFormatter={axisBytes} width={Y_WIDTH} {...AXIS} />
                <Tooltip
                  labelFormatter={(ts) => new Date(Number(ts)).toLocaleString("zh-CN")}
                  formatter={(v) => bytes(Number(v))}
                  contentStyle={TOOLTIP_STYLE}
                  labelStyle={TOOLTIP_LABEL_STYLE}
                />
                <Area dataKey="disk_used" name="硬盘" stroke="var(--color-chart-2)" fill="var(--color-chart-2)" fillOpacity={0.15} {...SERIES} connectNulls={false} />
              </AreaChart>
            </ResponsiveContainer>
          </Panel>
        </div>
      )}
    </div>
  )
}
