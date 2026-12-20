import { lazy, Suspense, useCallback, useEffect, useRef, useState } from "react"
import { LayoutGrid, List, Moon, Search, Sun, Wrench, X } from "lucide-react"

import { NodeCard } from "@/components/NodeCard"
import { NodeTable } from "@/components/NodeTable"
import { Summary } from "@/components/Summary"
import { RegionPicker, UNKNOWN_REGION } from "@/components/RegionPicker"
import { IpCapsule } from "@/components/IpCapsule"
import { BackgroundLayer, ThemeSettingsButton } from "@/components/ThemeSettings"
import { Button } from "@/components/ui/button"
import { Skeleton } from "@/components/ui/skeleton"
import { api, ApiError, apiWithRev, preview, useNodes, type Node } from "@/lib/api"
import { CONTINENT_ORDER, continentOf, type ContinentKey } from "@/lib/continents"
import { DisplayContext, parseThemeSettings, themeConfigOverrides } from "@/lib/display"
import {
  appliedFilter,
  defaultViewMode,
  isOfflineNode,
  matchesSearch,
  sortNodes,
  VIEW_MODE_KEY,
  type SortKey,
  type ViewMode,
} from "@/lib/filter"
import { daysUntil } from "@/lib/format"
import { chosenDark, THEME_CHOICE } from "@/lib/theme"

type Me = {
  hub_offset?: string
  authed: boolean
  site_name: string
  site_description: string
  public_page: boolean
}

// Split out because recharts is most of this bundle and the list page draws no
// chart. The landing page is 242 kB rather than 629 kB (77 kB gzipped against
// 188 kB), with the rest fetched immediately after it paints.
const loadDetail = () => import("@/components/NodeDetail").then((m) => ({ default: m.NodeDetail }))
const NodeDetail = lazy(loadDetail)

// `/node/{id}` is a real page: it survives a reload, can be linked to, and back
// leaves the detail view rather than the site. The hub serves index.html for any
// unknown path, so no server-side route is required.
function useNodeRoute() {
  // What the address names: a node, the list, or neither. `/` is the list and
  // so is `/index.html`, which the hub serves the page from as well;
  // `/node/5` is that node. Anything else is no page this theme has. It used
  // to get the list, which made a mistyped or stale link look like a working
  // one.
  const read = () => {
    const path = location.pathname.replace(/\/+$/, "")
    const match = path.match(/^\/node\/(\d+)$/)
    return { id: match ? Number(match[1]) : null, missing: !(match || path === "" || path === "/index.html") }
  }
  const [route, setRoute] = useState(read)
  useEffect(() => {
    const sync = () => setRoute(read())
    addEventListener("popstate", sync)
    return () => removeEventListener("popstate", sync)
  }, [])
  const navigate = useCallback((next: number | null) => {
    // The query rides along, so a filtered list that opens a node returns to
    // itself rather than to every machine again.
    if (next === null && history.state?.fromList) {
      history.back()
      return
    }
    const cur = read()
    if (next === null) history.replaceState({}, "", "/" + location.search)
    else history.pushState({ fromList: cur.id === null && !cur.missing }, "", "/node/" + next + location.search)
    setRoute({ id: next, missing: false })
    scrollTo(0, 0)
  }, [])
  return [route.id, navigate, route.missing] as const
}

function useTheme() {
  // localStorage throws in private modes and embedded WebViews with storage
  // blocked -- an unreadable preference degrades to following the system
  // rather than a SecurityError that takes the whole page down with it.
  const readChoice = () => {
    try {
      return chosenDark(localStorage.getItem(THEME_CHOICE))
    } catch {
      return null
    }
  }
  // "System mode" is the absence of an explicit choice: nothing stored. The
  // page tracks the scheme live while in it (below), and it ends at the first
  // manual toggle -- the only thing that ever writes a choice, see
  // `THEME_CHOICE`.
  const [followSystem, setFollowSystem] = useState(() => readChoice() === null)
  const [dark, setDark] = useState(() => readChoice() ?? matchMedia("(prefers-color-scheme: dark)").matches)
  useEffect(() => {
    document.documentElement.classList.toggle("dark", dark)
  }, [dark])
  // In system mode the page tracks the scheme live: it can flip while the tab
  // is open (sunset schedules, a keyboard dark-mode key), and a value read
  // once at mount would strand the page in yesterday's mode.
  useEffect(() => {
    if (!followSystem) return
    const mq = matchMedia("(prefers-color-scheme: dark)")
    const sync = () => setDark(mq.matches)
    mq.addEventListener("change", sync)
    return () => mq.removeEventListener("change", sync)
  }, [followSystem])
  // The browser chrome -- address bar, status bar -- takes its colour from
  // this meta. The two media-qualified metas in index.html answer for the
  // moment before JS runs; from here on the effective colour is whatever this
  // page resolved to, manual toggles and system flips alike, written as the
  // single value the current mode actually shows.
  useEffect(() => {
    document.querySelector('meta[name="theme-color"]')?.setAttribute("content", dark ? "#0a0a0a" : "#ffffff")
  }, [dark])
  return [dark, () => {
    const next = !dark
    // The toggle is the choice, and the only place one is stored. A page
    // that saved the scheme it happened to open in pinned every visitor to
    // their first visit's scheme, and following the system lasted exactly
    // that one visit.
    try {
      localStorage.setItem(THEME_CHOICE, next ? "dark" : "light")
    } catch {
      // The choice lives for this session only; that is the graceful outcome,
      // not an error worth surfacing.
    }
    setFollowSystem(false)
    setDark(next)
  }] as const
}

function setTitle(value: string) { document.title = value }

// When the theme config request fails (e.g. transient 502), keep the page
// readable while failing closed on third-party requests so a site that turned
// off external flags/FX never leaks traffic during an error.
const FAIL_CLOSED_CONFIG: Record<string, unknown> = { flags_cdn: "off", fx_api: "off" }

function isPlainObject(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v)
}

export default function App() {
  const [dark, toggleTheme] = useTheme()
  const [me, setMe] = useState<Me | null>(null)
  const [meError, setMeError] = useState("")
  const [themeConfig, setThemeConfig] = useState<Record<string, unknown>>({})
  const [configState, setConfigState] = useState<"loading" | "ready" | "error">("loading")
  const [configError, setConfigError] = useState("")
  const themeConfigRef = useRef<Record<string, unknown>>({})
  const themeRevRef = useRef<string | null>(null)
  const configReadyRef = useRef(false)
  const { nodes, error, closed, identity } = useNodes()
  const [open, go, missing] = useNodeRoute()
  const [search, setSearch] = useState("")
  const [offlineOnly, setOfflineOnly] = useState(false)
  const [sortBy, setSortBy] = useState<SortKey>("default")
  const [savedView, setSavedView] = useState<string | null>(() => {
    try {
      return localStorage.getItem(VIEW_MODE_KEY)
    } catch {
      return null
    }
  })

  const setViewMode = (mode: ViewMode) => {
    setSavedView(mode)
    try {
      localStorage.setItem(VIEW_MODE_KEY, mode)
    } catch {
      // Private/read-only storage: keep selection for this tab.
    }
  }

  const applyLoadedConfig = useCallback((raw: unknown, rev: string | null) => {
    if (!isPlainObject(raw)) {
      configReadyRef.current = false
      themeRevRef.current = null
      setThemeConfig(FAIL_CLOSED_CONFIG)
      setConfigState("error")
      setConfigError("服务器返回的主题配置格式无效")
      return false
    }
    themeConfigRef.current = raw
    themeRevRef.current = rev
    configReadyRef.current = true
    setThemeConfig(raw)
    setConfigState("ready")
    setConfigError("")
    return true
  }, [])

  const markConfigError = useCallback((message: string) => {
    configReadyRef.current = false
    themeRevRef.current = null
    setThemeConfig(FAIL_CLOSED_CONFIG)
    setConfigState("error")
    setConfigError(message || "主题配置加载失败")
  }, [])

  const reloadConfig = useCallback(async (): Promise<boolean> => {
    try {
      const { data, rev } = await apiWithRev<Record<string, unknown>>("/themes/komari-likely/config")
      return applyLoadedConfig(data, rev)
    } catch (e) {
      markConfigError(e instanceof Error ? e.message : "主题配置加载失败")
      return false
    }
  }, [applyLoadedConfig, markConfigError])

  const loadMe = useCallback(() => {
    // `|| "..."` because an empty message reads as no error: api() falls back to
    // res.statusText, which HTTP/2 and HTTP/3 removed, so a bodiless 502 from a
    // proxy arrives as "". The check below would then take the loading branch and
    // the retry button would never render.
    return Promise.allSettled([
      api<Me>("/me"),
      apiWithRev<Record<string, unknown>>("/themes/komari-likely/config"),
    ]).then(([meRes, cfgRes]) => {
      if (meRes.status === "rejected") {
        setMeError(meRes.reason instanceof Error ? meRes.reason.message || "网络错误" : "网络错误")
        return
      }
      const next = meRes.value
      setMe(next)
      setMeError("")
      // Closed site redirecting to /admin/: a 401 on theme config is expected.
      if (!next.public_page && !next.authed) return
      if (cfgRes.status === "fulfilled") {
        applyLoadedConfig(cfgRes.value.data, cfgRes.value.rev)
      } else {
        markConfigError(cfgRes.reason instanceof Error ? cfgRes.reason.message : "主题配置加载失败")
      }
    })
  }, [applyLoadedConfig, markConfigError])

  useEffect(() => {
    loadMe()
    // Warmed here rather than left to Suspense, which requests the chunk only
    // once a render reaches the detail view, itself waiting on /me. Without this
    // the split trades its first paint for a full-page skeleton over the first
    // node opened: 2.6s click-to-chart on 4G against 1.4s unsplit, 1.7s warm.
    void loadDetail()
  }, [loadMe])

  // The status page was closed while this tab was open. `me` holds whatever it
  // reported at load, so it is re-queried; the effect below then directs an
  // anonymous visitor to the panel rather than leaving them on a list that
  // stopped updating with only a red line to explain it.
  useEffect(() => {
    if (closed) void loadMe()
  }, [closed, loadMe])

  useEffect(() => {
    if (!preview && me && !me.public_page && !me.authed) location.href = "/admin/"
  }, [me])

  useEffect(() => {
    if (me && identity !== null && me.authed !== identity) location.reload()
  }, [me, identity])

  useEffect(() => {
    if (preview) return
    const check = () => {
      if (!document.hidden) void api<Me>("/me").then((fresh) => {
        if (me && me.authed !== fresh.authed) location.reload()
      }).catch(() => {})
    }
    document.addEventListener("visibilitychange", check)
    window.addEventListener("focus", check)
    return () => {
      document.removeEventListener("visibilitychange", check)
      window.removeEventListener("focus", check)
    }
  }, [me])

  // The operator's display settings, saved key by key: what the hub refuses
  // shows in the panel rather than half-applying here.
  //
  // Saves are serialized through one ref-held chain. HTTP/2 does not promise
  // that responses arrive in the order their requests were sent (multiplexed
  // streams, a proxy free to reorder), so two in-flight PUTs race for last
  // write -- 「恢复默认」firing nineteen keys while a URL field's blur commits
  // is the shape that lost, leaving the hub holding whichever landed later
  // rather than whichever the operator did. Appending each save to the tail of
  // the previous one eliminates the race entirely: the chain runs them in
  // order, and merges each patch into me.theme only as its own save succeeds,
  // still in order. The chain itself swallows failures so a rejected save
  // cannot wedge every later one behind it; the caller's promise keeps the
  // rejection so the panel can still show it.
  const saveQueue = useRef(Promise.resolve())
  const putConfig = useCallback(
    async (next: Record<string, unknown>) => {
      if (!configReadyRef.current) {
        throw new Error("当前配置未成功加载，已暂停保存以免覆盖原有设置，请先重新读取配置")
      }
      const headers = themeRevRef.current ? { "X-Theme-Config-Revision": themeRevRef.current } : undefined
      try {
        const { rev } = await apiWithRev<void>("/themes/komari-likely/config", {
          method: "PUT",
          headers,
          body: JSON.stringify(next),
        })
        themeConfigRef.current = next
        if (rev) themeRevRef.current = rev
        setThemeConfig(next)
      } catch (e) {
        if (e instanceof ApiError && (e.status === 409 || e.status === 412)) {
          const ok = await reloadConfig()
          throw new Error(
            ok
              ? "主题设置已在其他页面更新，已为你重新加载最新设置，请核对后再修改"
              : "主题设置已在其他页面更新，且重新加载失败，请稍后重试",
          )
        }
        throw e
      }
    },
    [reloadConfig],
  )
  const saveSettings = useCallback(
    (patch: Record<string, string>) => {
      const doSave = () => putConfig(themeConfigOverrides(themeConfigRef.current, patch))
      const p = saveQueue.current.then(doSave)
      saveQueue.current = p.catch(() => {})
      return p
    },
    [putConfig],
  )
  const resetSettings = useCallback(() => {
    const doReset = () => putConfig({})
    const p = saveQueue.current.then(doReset)
    saveQueue.current = p.catch(() => {})
    return p
  }, [putConfig])

  // What is alive above what is not -- komari's order -- then the order the
  // operator set in the panel.
  const sorted = [...(nodes ?? [])].sort(
    (a, b) => Number(b.online) - Number(a.online) || a.sort - b.sort || a.id - b.id,
  )
  const selected = sorted.find((n) => n.id === open)
  // The group filter is a dimension the operator files servers under; the list
  // stays flat otherwise, as it always was.
  //
  // The filter is part of the address: a shared link opens on the same slice.
  // What the address asks for is kept as asked; whether it names a slice --
  // any -- is decided once the pills are known, below.
  const readFilter = () => {
    const q = new URLSearchParams(location.search)
    return { key: q.get("group") ?? "", kind: q.get("kind") ?? "" }
  }
  const [requested, setRequested] = useState(readFilter)
  const pick = (key: string, kind = "group") => {
    const url = new URL(location.href)
    if (key) {
      url.searchParams.set("group", key)
      url.searchParams.set("kind", kind)
    } else {
      url.searchParams.delete("group")
      url.searchParams.delete("kind")
    }
    history.replaceState(history.state, "", url)
    setRequested(readFilter())
  }
  useEffect(() => {
    const sync = () => setRequested(readFilter())
    addEventListener("popstate", sync)
    return () => removeEventListener("popstate", sync)
  }, [])

  // The keyboard way out of a node page, matching how its card opens: Tab to
  // it, Enter in, Esc out.
  useEffect(() => {
    const back = (e: KeyboardEvent) => {
      if (e.key === "Escape" && open !== null) go(null)
    }
    addEventListener("keydown", back)
    return () => removeEventListener("keydown", back)
  }, [open, go])
  const groups = [...new Set(sorted.map((n) => n.group).filter(Boolean))].sort((a, b) => a.localeCompare(b, "zh-Hans-CN"))
  const expiry = (n: Node) => (n.billing_hidden ? null : daysUntil(n.expires_at))
  const expiring = sorted.filter((n) => {
    const left = expiry(n)
    return left !== null && left >= 0 && left <= 7
  })
  const expired = sorted.filter((n) => (expiry(n) ?? 0) < 0)
  const knownRegions = [...new Set(sorted.map((n) => continentOf(n.country)))]
    .filter((r): r is ContinentKey => r !== "")
    .sort((a, b) => CONTINENT_ORDER.indexOf(a) - CONTINENT_ORDER.indexOf(b))
  const hasUnknownRegion = sorted.some((n) => !n.country)
  const regions = hasUnknownRegion ? [...knownRegions, UNKNOWN_REGION] : knownRegions
  const matchesRegion = (n: Node, region: string) =>
    region === UNKNOWN_REGION ? !n.country : continentOf(n.country) === region
  const count = (region: string) => sorted.filter((n) => matchesRegion(n, region)).length
  // The pills stay thumb-sized on a phone (44px is the smallest a finger hits
  // without missing) and drop back to their compact height from sm up, so the
  // desktop row looks exactly as it did. The RegionPicker trigger wears the
  // same classes, so it grows with them.
  const pill = (active: boolean) =>
    `frost-chip inline-flex min-h-11 items-center gap-1 rounded-full border px-2.5 py-1 text-xs transition-colors sm:min-h-0 ${active ? "border-primary bg-secondary font-medium" : "text-muted-foreground hover:bg-muted"}`

  // `/node/{id}` is a page people bookmark and share, so the tab needs the node's
  // name. The site name rather than a fixed string, since the hub lets an operator
  // rename the site.
  useEffect(() => {
    setTitle([selected?.name, me?.site_name || "Monitor"].filter(Boolean).join(" · "))
  }, [selected?.name, me?.site_name])

  // One class on the root frosts every surface while a background picture is
  // painted, and changes nothing while one is not; the picture itself is
  // BackgroundLayer's business. The accompanying variable is how solid the
  // frost is, as the operator set it -- a number the CSS in index.css turns
  // into the card and popover alphas. This must run even on the error and
  // loading shapes below.
  useEffect(() => {
    const parsed = parseThemeSettings(themeConfig)
    document.documentElement.classList.toggle("bg-on", parsed.bg.enabled && !!(parsed.bg.desktop || parsed.bg.mobile))
    document.documentElement.style.setProperty("--card-opacity", `${parsed.bg.cardOpacity}%`)
    document.documentElement.style.setProperty("--card-blur", `${parsed.bg.cardBlur}px`)
    document.documentElement.style.setProperty("--content-w", `${parsed.layout.contentWidth}px`)
  }, [themeConfig])

  // The description the operator wrote is both page copy and the meta a crawler
  // reads; the page keeps its own copy current with whatever /me reported.
  useEffect(() => {
    const text = me?.site_description?.trim() ?? ""
    let meta = document.querySelector<HTMLMetaElement>('meta[name="description"]')
    if (text) {
      if (!meta) {
        meta = document.createElement("meta")
        meta.name = "description"
        document.head.appendChild(meta)
      }
      meta.content = text
    }
  }, [me?.site_description])

  // Only while there is nothing else to show. Once `me` has loaded, a later
  // failure belongs beside the page rather than over it.
  if (!me) return (
    <div className="grid min-h-svh place-items-center p-6 text-sm text-muted-foreground">
      {meError ? <div className="space-y-3 text-center"><p role="alert">加载失败：{meError}</p><Button onClick={loadMe}>重试</Button></div> : "加载中…"}
    </div>
  )

  // The status page is closed and nobody is signed in: redirect to the panel.
  if (!me.public_page && !me.authed) return preview ? <p className="p-6">访客预览 · 公开状态页已关闭</p> : null
  if (identity !== null && identity !== me.authed) return null

  // What this page shows, as the operator set it in `/api/themes/komari-likely/config`.
  const ts = parseThemeSettings(themeConfig)

  // Legacy addresses prefer an explicit group. New links also carry the dimension.
  const kind = requested.kind || (groups.includes(requested.key) ? "group"
    : requested.key === "即将到期" ? "expiry"
    : regions.includes(requested.key) ? "region" : "country")
  const wanted = kind === "expiry" && requested.key === "即将到期" ? "soon" : requested.key
  const group = appliedFilter(wanted, (name) => {
    if (kind === "country") return ts.display.region && sorted.some(n => n.country === name)
    if (kind === "region") return ts.display.region && regions.includes(name)
    if (kind === "expiry") return ts.display.expiring && (name === "soon" ? expiring.length > 0 : name === "past" && expired.length > 0)
    return kind === "group" && groups.includes(name)
  })
  const active = (name: string, dimension: string) => kind === dimension && group === name
  const inGroup = (n: Node) => kind === "expiry"
    ? (group === "soon" ? expiring : expired).includes(n)
    : kind === "group" ? n.group === group : kind === "country" ? n.country === group : matchesRegion(n, group)
  const shown = group ? sorted.filter(inGroup) : sorted
  const offlineInShown = shown.filter(isOfflineNode).length
  const displayed = sortNodes(
    shown.filter((n) => (!offlineOnly || isOfflineNode(n)) && matchesSearch(n, search)),
    sortBy,
  )
  const viewMode = defaultViewMode(savedView, sorted.length)
  const exitPreviewUrl = (() => {
    if (!preview) return "/"
    const url = new URL(location.href)
    url.searchParams.delete("visitor")
    return `${url.pathname}${url.search}${url.hash}` || "/"
  })()

  return (
    <DisplayContext value={ts.display}>
    <div className="relative isolate min-h-svh">
      {preview && (
        <div className="flex flex-wrap items-center justify-center gap-3 bg-secondary px-4 py-2 text-center text-sm">
          <span>访客预览 · 不使用管理员登录信息</span>
          <a href={exitPreviewUrl} className="underline hover:opacity-80">退出预览</a>
        </div>
      )}
      <BackgroundLayer bg={ts.bg} dark={dark} />
      <header className="sticky top-0 z-10 border-b bg-background/80 backdrop-blur">
        <div className="mx-auto max-w-[var(--content-w,1400px)] px-4 py-3 sm:px-6">
          {/* One way back to the list among the detail page's own; an
              operator's logo sits beside the site name. */}
          <div className="flex items-center gap-2 sm:gap-3">
            {ts.layout.logo && (
              // max-w-32: an over-wide logo is clamped, or it pushes the site
              // name and the header's buttons off the right edge of a phone.
              <img src={ts.layout.logo} alt="" className="h-6 max-w-32 w-auto shrink-0 rounded-sm" loading="lazy" />
            )}
            <button className="min-w-0 truncate font-semibold transition-opacity hover:opacity-70" onClick={() => go(null)}>
              {me.site_name || "Monitor"}
            </button>
            {me.site_description?.trim() && (
              <span className="min-w-0 truncate text-xs text-muted-foreground">{me.site_description.trim()}</span>
            )}
            <div className="flex-1" />
            {/* Desktop displays explicit text so first-time visitors can find
                sign-in/admin without hovering; mobile stays compact at 44px. */}
            <Button variant="ghost" size="sm" asChild className="shrink-0 gap-1.5 max-sm:h-11 max-sm:px-1">
              <a href="/admin/" title={me.authed ? "进入后台" : "登录"} aria-label={me.authed ? "进入后台" : "登录"}>
                <Wrench className="hidden size-4 sm:inline" />
                <span>{me.authed ? "后台" : "登录"}</span>
              </a>
            </Button>
            {me.authed && (
              <ThemeSettingsButton
                settings={ts}
                configState={configState}
                configError={configError}
                onReloadConfig={reloadConfig}
                onSave={saveSettings}
                onReset={resetSettings}
              />
            )}
            <Button
              variant="ghost"
              size="icon"
              onClick={toggleTheme}
              title="切换本机深浅色"
              aria-label="切换深浅色"
              className="shrink-0 max-sm:size-11"
            >
              {dark ? <Sun /> : <Moon />}
            </Button>
          </div>
        </div>
      </header>

      <main className="mx-auto max-w-[var(--content-w,1400px)] space-y-5 px-4 py-4 sm:px-6">
        {me.authed && configState === "error" && (
          <div
            role="alert"
            className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-2 text-xs text-red-700 dark:text-red-300"
          >
            <span>主题配置加载失败（{configError}），当前按安全默认值显示并已暂停保存，避免覆盖原设置。</span>
            <button
              type="button"
              onClick={() => void reloadConfig()}
              className="shrink-0 font-medium underline underline-offset-2 hover:opacity-80"
            >
              重新加载配置
            </button>
          </div>
        )}
        {error && <p className="text-sm text-destructive">{error}</p>}

        {missing ? (
          <p className="py-16 text-center text-sm text-muted-foreground">
            没有这个页面：{location.pathname}。<button className="underline" onClick={() => go(null)}>返回状态页</button>
          </p>
        ) : open !== null ? (
          !nodes ? (
            <Skeleton className="h-96" />
          ) : selected ? (
            <Suspense fallback={<Skeleton className="h-96" />}>
              <NodeDetail node={selected} onBack={() => go(null)} />
            </Suspense>
          ) : (
            <p className="py-16 text-center text-sm text-muted-foreground">
              服务器不存在或未公开。<button className="underline" onClick={() => go(null)}>返回列表</button>
            </p>
          )
        ) : !nodes ? (
          <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
            {[0, 1, 2].map((i) => (
              <Skeleton key={i} className="h-72" />
            ))}
          </div>
        ) : (
          <>
            {requested.key && !group && <p className="text-sm text-muted-foreground">原筛选已不可用，已显示全部节点。<button className="underline" onClick={() => pick("")}>清除筛选</button></p>}
            {group && kind === "country" && <button className={pill(true)} onClick={() => pick("")}>国家或地区 · {group} ×</button>}
            <Summary
              offset={me.hub_offset}
              nodes={shown}
              showCost={me.authed || (ts.display.costPublic && shown.some((n) => !n.billing_hidden))}
              showBusiest={ts.display.busiest}
              offlineOnly={offlineOnly}
              onToggleOffline={() => setOfflineOnly((v) => !v)}
              onOpenNode={go}
            />
            {(groups.length > 0 || (ts.display.expiring && (expiring.length + expired.length > 0)) || (ts.display.region && regions.length > 0)) && (
              <div className="flex flex-wrap items-center gap-1.5">
                <button onClick={() => pick("")} className={pill(group === "")}>
                  全部 {sorted.length}
                </button>
                {ts.display.expiring && expiring.length + expired.length > 0 && <>
                  <button onClick={() => pick(active("past", "expiry") ? "" : "past", "expiry")} disabled={!expired.length} className={pill(active("past", "expiry"))}>
                    已过期 <span className="text-red-700 dark:text-red-400">{expired.length}</span>
                  </button>
                  <button onClick={() => pick(active("soon", "expiry") ? "" : "soon", "expiry")} disabled={!expiring.length} className={pill(active("soon", "expiry"))}>
                    7 天内到期 {expiring.length}
                  </button>
                </>}
                {groups.map((g) => (
                  <button key={g} onClick={() => pick(active(g, "group") ? "" : g)} className={pill(active(g, "group"))}>
                    {(regions.includes(g) || ["已过期", "7 天内到期", "即将到期"].includes(g)) ? "分组 · " : ""}{g} {sorted.filter((n) => n.group === g).length}
                  </button>
                ))}
                {/* Many countries would swallow the row, so they wait behind one
                    trigger: the globe, until a country is picked. */}
                {ts.display.region && regions.length > 0 && (
                  <RegionPicker
                    regions={regions}
                    selected={kind === "region" && regions.includes(group) ? group : ""}
                    onSelect={(r) => pick(active(r, "region") ? "" : r, "region")}
                    countOf={count}
                    trigger={pill(kind === "region" && regions.includes(group))}
                  />
                )}
              </div>
            )}
            {sorted.length > 0 && (
              <div className="flex flex-wrap items-center gap-2">
                <div className="relative min-w-0 flex-1 sm:max-w-xs">
                  <Search className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
                  <input
                    type="text"
                    value={search}
                    onChange={(e) => setSearch(e.target.value)}
                    placeholder="搜索名称、标签、分组、地区…"
                    aria-label="搜索服务器"
                    className="frost-chip h-9 w-full min-w-0 rounded-md border bg-transparent pr-8 pl-8 text-xs outline-none placeholder:text-muted-foreground focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50"
                  />
                  {search && (
                    <button
                      type="button"
                      onClick={() => setSearch("")}
                      aria-label="清空搜索"
                      className="absolute top-1/2 right-2 -translate-y-1/2 rounded p-0.5 text-muted-foreground hover:text-foreground"
                    >
                      <X className="size-3.5" />
                    </button>
                  )}
                </div>
                {(offlineInShown > 0 || offlineOnly) && (
                  <button
                    type="button"
                    onClick={() => setOfflineOnly((v) => !v)}
                    aria-pressed={offlineOnly}
                    className={`frost-chip inline-flex h-9 items-center gap-1 rounded-md border px-2.5 text-xs transition-colors ${
                      offlineOnly
                        ? "border-red-600/60 bg-red-500/15 font-medium text-red-700 dark:text-red-300"
                        : "border-red-600/30 text-red-700 hover:bg-red-500/10 dark:text-red-400"
                    }`}
                  >
                    仅看离线 <span className="tnum">{offlineInShown}</span>
                  </button>
                )}
                <div className="ml-auto flex items-center gap-2">
                  <select
                    aria-label="排序方式"
                    value={sortBy}
                    onChange={(e) => setSortBy(e.target.value as SortKey)}
                    className="frost-chip h-9 rounded-md border bg-background px-2.5 text-xs outline-none focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50"
                  >
                    <option value="default">默认顺序</option>
                    <option value="offline">离线优先</option>
                    <option value="cpu">CPU 降序</option>
                    <option value="mem">内存降序</option>
                    <option value="traffic">流量占比降序</option>
                    <option value="expiry">即将到期</option>
                  </select>
                  <div className="frost-chip inline-flex h-9 items-center rounded-md border p-0.5" role="group" aria-label="视图切换">
                    <button
                      type="button"
                      onClick={() => setViewMode("cards")}
                      aria-pressed={viewMode === "cards"}
                      aria-label="卡片视图"
                      title="卡片视图"
                      className={`inline-flex h-full items-center gap-1 rounded-sm px-2 text-xs transition-colors ${
                        viewMode === "cards" ? "bg-secondary font-medium text-foreground" : "text-muted-foreground hover:text-foreground"
                      }`}
                    >
                      <LayoutGrid className="size-3.5" />
                      <span className="hidden sm:inline">卡片</span>
                    </button>
                    <button
                      type="button"
                      onClick={() => setViewMode("table")}
                      aria-pressed={viewMode === "table"}
                      aria-label="表格视图"
                      title="紧凑表格视图"
                      className={`inline-flex h-full items-center gap-1 rounded-sm px-2 text-xs transition-colors ${
                        viewMode === "table" ? "bg-secondary font-medium text-foreground" : "text-muted-foreground hover:text-foreground"
                      }`}
                    >
                      <List className="size-3.5" />
                      <span className="hidden sm:inline">表格</span>
                    </button>
                  </div>
                </div>
              </div>
            )}
            {shown.length === 0 ? (
              <div className="py-16 text-center text-sm text-muted-foreground">
                <p>还没有服务器</p>
                <p className="mt-1 text-xs">{me.authed ? <a className="underline" href="/admin/nodes">添加第一台服务器</a> : "管理员可从右上角登录并添加服务器"}</p>
              </div>
            ) : displayed.length === 0 ? (
              <div className="py-16 text-center text-sm text-muted-foreground">
                <p>没有匹配的服务器</p>
                <button
                  type="button"
                  className="mt-2 text-xs underline hover:text-foreground"
                  onClick={() => {
                    setSearch("")
                    setOfflineOnly(false)
                  }}
                >
                  清除筛选
                </button>
              </div>
            ) : viewMode === "table" ? (
              <NodeTable nodes={displayed} onOpen={go} show={ts.display} />
            ) : (
              <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
                {displayed.map((n: Node) => (
                  <NodeCard key={n.id} node={n} onOpen={go} show={ts.display} authed={me.authed} />
                ))}
              </div>
            )}
          </>
        )}
      </main>
      {ts.display.ipCapsule && <IpCapsule />}
    </div>
    </DisplayContext>
  )
}
